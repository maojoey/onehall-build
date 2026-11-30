//! File transfer between two halls over a loopback that can break, lose
//! chunks, flip a byte or run slowly; and browser uploads.
use super::*;
use crate::cross::{
    uploads::{ChunkError, Uploads},
    xfer::Limits,
    xfer_store as xs,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const CHUNK: usize = 64 * 1024;

fn small() -> Limits {
    Limits {
        max_file_bytes: 64 * 1024 * 1024,
        max_files: 8,
        chunk: CHUNK,
        window: 4 * CHUNK as u64,
        partial_ttl: Duration::from_secs(60),
        stall: Duration::from_millis(300),
        probe: 0,
    }
}

async fn xpair(limits: Limits) -> (Hall, Hall) {
    let peers = Arc::new(Mutex::new(HashMap::new()));
    let (hq, br) = (hall_with("hq", "hq", &peers, limits.clone()).await, hall_with("br", "branch", &peers, limits).await);
    store::grant(&br.db, "hq", None, None).await.unwrap();
    store::grant(&hq.db, "br", None, None).await.unwrap();
    (hq, br)
}

fn cwd(h: &Hall) -> PathBuf {
    h._dir.path().canonicalize().unwrap()
}

/// Bytes that differ from place to place, so a misplaced chunk shows.
fn make_file(dir: &Path, name: &str, size: usize) -> PathBuf {
    let data: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(31).wrapping_add(i >> 8)) as u8).collect();
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    p
}
fn sha_of(p: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(p).unwrap()))
}

async fn tick(engines: &[&Arc<Engine>]) {
    for e in engines {
        e.tick().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
}
macro_rules! until {
    ($e:expr, $c:expr) => {
        until_at($e, $c, line!()).await
    };
}
/// Ticks until `cond` holds (panics after ten seconds).
async fn until_at<F: FnMut() -> bool>(engines: &[&Arc<Engine>], mut cond: F, line: u32) {
    for _ in 0..1000 {
        if cond() {
            return;
        }
        tick(engines).await;
    }
    panic!("the condition on line {line} did not come true");
}
fn link(hq: &Hall, br: &Hall, up: bool) {
    hq.net.down.store(!up, Ordering::SeqCst);
    br.net.down.store(!up, Ordering::SeqCst);
}
fn out_with(to: &str, id: &str, cwd: PathBuf, files: &[&str]) -> Outgoing {
    let mut o = out(to, "with files");
    o.request_id = Some(id.into());
    o.origin_cwd = Some(cwd);
    o.files = files.iter().map(|f| (*f).to_owned()).collect();
    o
}
async fn views(h: &Hall) -> Vec<crate::cross::xfer::XferView> {
    h.engine.xfers().view(50).await.unwrap()
}
fn part_files(h: &Hall) -> usize {
    std::fs::read_dir(h._dir.path().join("data").join("xfer-part")).map(|d| d.count()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_arrives_in_chunks_with_its_hash_and_the_work_starts_after_it() {
    // A slow, loaded machine (Windows CI) must not look like a stall here: the
    // test asserts every chunk is sent exactly once.
    let (hq, br) = xpair(Limits { stall: Duration::from_secs(5), ..small() }).await;
    let size = 40 * CHUNK + 123;
    let src = make_file(&cwd(&hq), "big.bin", size);
    let row = hq.engine.dispatch(out_with("br", "x1", cwd(&hq), &["big.bin"])).await.unwrap();
    assert_eq!(row.files_pending, 1);
    let e = [&hq.engine, &br.engine];
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ").to_owned();
    assert_eq!(sha_of(Path::new(&path)), sha_of(&src));
    // Contiguous, in order, one chunk each, the last one short.
    let offsets = hq.net.chunks.lock().unwrap().clone();
    assert_eq!(offsets.len(), 41);
    assert!(offsets.iter().enumerate().all(|(i, o)| *o == (i * CHUNK) as u64));
    until!(&e, || views_blocking(&hq).iter().all(|v| v.xfer.status == "complete"));
    let item = store::item_by_request(&br.db, "hq", "x1").await.unwrap().unwrap();
    assert_eq!(item.files_pending, 0);
    assert_eq!(hq.engine.status("x1").await.unwrap().files_pending, 0);
    assert_eq!(part_files(&br), 0, "the partial file is gone once the file is in place");
}

fn views_blocking(h: &Hall) -> Vec<crate::cross::xfer::XferView> {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(views(h)))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_waits_for_its_files_and_nothing_else_waits_for_it() {
    let (hq, br) = xpair(small()).await;
    make_file(&cwd(&hq), "big.bin", 30 * CHUNK);
    hq.net.chunk_budget.store(5, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "w1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    let item = store::item_by_request(&br.db, "hq", "w1").await.unwrap().unwrap();
    assert_eq!((item.status.as_str(), item.files_pending), ("queued", 1));
    assert!(br.fake.started.lock().unwrap().is_empty(), "work does not start with files missing");
    // Work that arrives later, with no files, does not wait behind it.
    // (The branch cannot reach the headquarters, so no more of the file comes.)
    hq.net.chunk_budget.store(-1, Ordering::SeqCst);
    hq.net.down.store(false, Ordering::SeqCst);
    let mut o = out("br", "after");
    o.request_id = Some("w3".into());
    hq.engine.dispatch(o).await.unwrap();
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    assert!(br.fake.started.lock().unwrap()[0].2.contains("after"));
    let w1 = store::item_by_request(&br.db, "hq", "w1").await.unwrap().unwrap();
    assert_eq!((w1.status.as_str(), w1.files_pending), ("queued", 1), "still waiting for its file");
    // The link is whole again and the first item's file arrives; it starts when the member is free.
    br.net.down.store(false, Ordering::SeqCst);
    br.engine.link_up().await;
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "ok".into() });
    until!(&e, || br.fake.started.lock().unwrap().len() == 2);
    assert!(br.fake.started.lock().unwrap()[1].2.contains("附件"), "the item with files started once they were in");
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_dropped_link_the_file_goes_on_from_what_the_receiver_holds() {
    // This test is about the resume on `link_up` alone. The quiet-timer resync
    // (a lost chunk asked for again) is meant to re-send, so it is kept out of
    // the way: on a loaded machine 300 ms of quiet is not a lost chunk here.
    let (hq, br) = xpair(Limits { stall: Duration::from_secs(60), ..small() }).await;
    let src = make_file(&cwd(&hq), "big.bin", 60 * CHUNK + 5);
    hq.net.chunk_budget.store(20, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "d1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    until!(&e, || views_blocking(&br).iter().any(|v| v.offset == 20 * CHUNK as u64));
    let before = hq.net.chunks.lock().unwrap().len();
    assert_eq!(before, 20);
    link(&hq, &br, true);
    br.engine.link_up().await;
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let after: Vec<u64> = hq.net.chunks.lock().unwrap()[before..].to_vec();
    assert_eq!(after[0], 20 * CHUNK as u64, "it resumed at the confirmed offset, not at zero");
    assert_eq!(before + after.len(), 61, "no chunk was sent twice");
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_chunk_is_noticed_and_asked_for_again() {
    let (hq, br) = xpair(small()).await;
    let src = make_file(&cwd(&hq), "big.bin", 30 * CHUNK);
    hq.engine.dispatch(out_with("br", "g1", cwd(&hq), &["big.bin"])).await.unwrap();
    // The link goes away for a moment while the receiver is mid-file, with
    // chunks in flight: nobody tells the sender.
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.chunks.lock().unwrap().len() >= 6);
    link(&hq, &br, false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    link(&hq, &br, true);
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_of_the_receiver_goes_on_from_the_partial_file() {
    let (hq, br) = xpair(small()).await;
    let src = make_file(&cwd(&hq), "big.bin", 50 * CHUNK + 1);
    hq.net.chunk_budget.store(18, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "r1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    until!(&e, || views_blocking(&br).iter().any(|v| v.offset == 18 * CHUNK as u64));
    // The process ends: everything in memory is gone, the database and the disk stay.
    let br2 = Engine::with_limits(br.db.clone(), br.fake.clone(), br.net.clone(), br._dir.path().join("data"), small());
    br.peers.lock().unwrap().insert("br".into(), br2.clone());
    let before = hq.net.chunks.lock().unwrap().len();
    link(&hq, &br, true);
    br2.link_up().await;
    let e2 = [&hq.engine, &br2];
    until!(&e2, || br.fake.started.lock().unwrap().len() == 1);
    assert_eq!(hq.net.chunks.lock().unwrap()[before], 18 * CHUNK as u64);
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_of_the_sender_goes_on_too() {
    let (hq, br) = xpair(small()).await;
    let src = make_file(&cwd(&hq), "big.bin", 50 * CHUNK + 1);
    hq.net.chunk_budget.store(18, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "s1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    let hq2 = Engine::with_limits(hq.db.clone(), hq.fake.clone(), hq.net.clone(), hq._dir.path().join("data"), small());
    hq.peers.lock().unwrap().insert("hq".into(), hq2.clone());
    let before = hq.net.chunks.lock().unwrap().len();
    link(&hq, &br, true);
    // The receiver notices the quiet and asks again; the new sender has only the path.
    let e2 = [&hq2, &br.engine];
    until!(&e2, || br.fake.started.lock().unwrap().len() == 1);
    assert!(hq.net.chunks.lock().unwrap()[before] >= 18 * CHUNK as u64 - 4 * CHUNK as u64, "it did not start over");
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_hash_is_fetched_once_more_from_zero() {
    let (hq, br) = xpair(Limits { stall: Duration::from_secs(60), ..small() }).await;
    let src = make_file(&cwd(&hq), "big.bin", 10 * CHUNK);
    hq.net.corrupt_next.store(true, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "m1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    assert_eq!(hq.net.chunks.lock().unwrap().len(), 20, "the whole file was sent twice");
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_wrong_hash_fails_the_file_with_a_reason_and_the_sender_hears_it() {
    let (hq, br) = xpair(Limits { stall: Duration::from_secs(60), ..small() }).await;
    let src = make_file(&cwd(&hq), "big.bin", 10 * CHUNK);
    let row = hq.engine.dispatch(out_with("br", "m2", cwd(&hq), &["big.bin"])).await.unwrap();
    // The file changes under the sender after it was measured.
    let mut data = std::fs::read(&src).unwrap();
    data[100] ^= 1;
    std::fs::write(&src, data).unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || views_blocking(&br).iter().any(|v| v.xfer.status == "failed"));
    let v = views_blocking(&br).into_iter().find(|v| v.xfer.status == "failed").unwrap();
    assert!(v.xfer.reason.contains("sha256"), "{}", v.xfer.reason);
    for _ in 0..300 {
        if futures_block(hq.engine.status("m2")).unwrap().status == "failed" {
            break;
        }
        tick(&e).await;
    }
    let out = hq.engine.status(&row.request_id).await.unwrap();
    assert!(out.result.contains("附件") && out.result.contains("sha256"), "{}", out.result);
    assert!(br.fake.started.lock().unwrap().is_empty());
    assert_eq!(part_files(&br), 0);
    assert_eq!(hq.net.chunks.lock().unwrap().len(), 20, "one retry, not more");
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_dispatch_cancels_its_transfers_at_both_ends() {
    let (hq, br) = xpair(small()).await;
    make_file(&cwd(&hq), "big.bin", 40 * CHUNK);
    hq.net.chunk_budget.store(10, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "c1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    until!(&e, || part_files(&br) == 1);
    hq.engine.cancel_sent("c1").await.unwrap();
    link(&hq, &br, true);
    until!(&e, || views_blocking(&br).iter().all(|v| v.xfer.status == "cancelled") && views_blocking(&hq).iter().all(|v| v.xfer.status == "cancelled"));
    let sent = hq.net.chunks.lock().unwrap().len();
    for _ in 0..20 {
        tick(&e).await;
    }
    assert_eq!(hq.net.chunks.lock().unwrap().len(), sent, "no chunk after the stop");
    assert_eq!(part_files(&br), 0);
    let item = store::item_by_request(&br.db, "hq", "c1").await.unwrap().unwrap();
    assert_eq!(item.status, "stopped_by_sender");
    assert!(br.fake.started.lock().unwrap().is_empty());
    assert_eq!(hq.engine.status("c1").await.unwrap().files_pending, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_stopping_a_waiting_item_cancels_its_transfers_too() {
    let (hq, br) = xpair(small()).await;
    make_file(&cwd(&hq), "big.bin", 40 * CHUNK);
    hq.net.chunk_budget.store(10, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "o1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    let item = store::item_by_request(&br.db, "hq", "o1").await.unwrap().unwrap();
    br.engine.owner_cancel(&item.item_id, item.revision).await.unwrap();
    assert!(views_blocking(&br).iter().all(|v| v.xfer.status == "cancelled"));
    assert_eq!(part_files(&br), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn control_frames_pass_while_a_big_file_is_on_its_way() {
    let (hq, br) = xpair(small()).await;
    make_file(&cwd(&hq), "big.bin", 60 * CHUNK);
    br.net.chunk_delay_ms.store(0, Ordering::SeqCst);
    hq.net.chunk_delay_ms.store(25, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "k1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.chunks.lock().unwrap().len() >= 3);
    let t = std::time::Instant::now();
    let members = hq.engine.query("br", "members").await.unwrap();
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    assert!(members.as_array().is_some());
    // And a stop goes through at once, with the file far from done.
    assert!(hq.net.chunks.lock().unwrap().len() < 60);
    hq.engine.cancel_sent("k1").await.unwrap();
    until!(&e, || futures_block(store::item_by_request(&br.db, "hq", "k1")).unwrap().is_some_and(|i| i.status == "stopped_by_sender"));
    assert!(hq.net.chunks.lock().unwrap().len() < 60, "the file was not finished first");
}

#[tokio::test(flavor = "multi_thread")]
async fn result_files_come_back_in_chunks_and_wait_holds_until_they_are_here() {
    let (hq, br) = xpair(small()).await;
    let mut o = out("br", "make a file");
    o.request_id = Some("b1".into());
    hq.engine.dispatch(o).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let item = store::item_by_request(&br.db, "hq", "b1").await.unwrap().unwrap();
    let src = make_file(&cwd(&br), "report.bin", 30 * CHUNK + 7);
    br.engine.reply(&item.item_id, "see the file", &["report.bin".into()], &cwd(&br)).await.unwrap();
    br.net.chunk_budget.store(8, Ordering::SeqCst);
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "x".into() });
    until!(&e, || br.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    let row = hq.engine.wait("b1", Duration::from_millis(300)).await.unwrap();
    assert_eq!((row.status.as_str(), row.result_pending), ("done", 1), "done, but its file is not all here: {row:?}");
    let before = br.net.chunks.lock().unwrap().len();
    link(&hq, &br, true);
    hq.engine.link_up().await;
    let row = hq.engine.wait("b1", Duration::from_secs(8)).await.unwrap_or_else(|e| panic!("{e:?}"));
    // `wait` does not tick: drive the halls until the file is complete.
    drop(row);
    until!(&e, || views_blocking(&hq).iter().filter(|v| v.xfer.kind == "result").all(|v| v.xfer.status == "complete"));
    let row = hq.engine.status("b1").await.unwrap();
    assert_eq!(row.result_pending, 0);
    let refs: Vec<FileRef> = serde_json::from_str(&row.result_files).unwrap();
    assert_eq!(sha_of(Path::new(&refs[0].path)), sha_of(&src));
    assert_eq!(br.net.chunks.lock().unwrap()[before], 8 * CHUNK as u64, "resumed where it stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_partial_is_failed_and_removed_after_the_ttl() {
    let mut limits = small();
    limits.partial_ttl = Duration::from_millis(600);
    limits.stall = Duration::from_secs(30);
    let (hq, br) = xpair(limits).await;
    make_file(&cwd(&hq), "big.bin", 30 * CHUNK);
    hq.net.chunk_budget.store(6, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "t1", cwd(&hq), &["big.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || hq.net.down.load(Ordering::SeqCst));
    link(&hq, &br, false);
    until!(&e, || part_files(&br) == 1);
    tokio::time::sleep(Duration::from_millis(900)).await;
    br.engine.xfers().gc().await;
    assert_eq!(part_files(&br), 0);
    let item = store::item_by_request(&br.db, "hq", "t1").await.unwrap().unwrap();
    assert_eq!(item.status, "failed");
    assert!(item.result.contains("附件"), "{}", item.result);
    assert!(views_blocking(&br).iter().all(|v| v.xfer.status == "failed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_over_the_limit_or_with_bad_names_are_refused() {
    let mut limits = small();
    limits.max_file_bytes = 100 * 1024;
    let (hq, br) = xpair(limits).await;
    make_file(&cwd(&hq), "huge.bin", 200 * 1024);
    let err = hq.engine.dispatch(out_with("br", "l1", cwd(&hq), &["huge.bin"])).await.unwrap_err();
    assert!(err.message.contains("larger than the limit"), "{}", err.message);
    // A sender that does not keep to the limits is refused by the receiver.
    let mut e = env("hq", "l2", 1);
    let meta = |name: &str, size: u64| FileMeta { xfer_id: "0123456789abcdef".into(), name: name.into(), size, sha256: "a".repeat(64) };
    e.files = vec![meta("big.bin", 1 << 40)];
    assert!(matches!(br.engine.receive(false, e.clone()).await.unwrap(), super::super::wire::Ack::Denied { code, .. } if code == "bad_files"));
    let mut e = env("hq", "l3", 1);
    e.files = vec![meta("../evil", 10)];
    assert!(matches!(br.engine.receive(false, e).await.unwrap(), super::super::wire::Ack::Denied { code, .. } if code == "bad_files"));
    let mut e = env("hq", "l4", 1);
    e.files = vec![meta("a.txt", 1), FileMeta { xfer_id: "fedcba9876543210".into(), ..meta("a.txt", 1) }];
    assert!(matches!(br.engine.receive(false, e).await.unwrap(), super::super::wire::Ack::Denied { .. }));
    assert!(views_blocking_pair(&br).is_empty(), "nothing was left behind by the refusals");
}
fn views_blocking_pair(h: &Hall) -> Vec<crate::cross::xfer::XferView> {
    futures_block(views(h))
}
fn futures_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

#[tokio::test(flavor = "multi_thread")]
async fn same_hall_files_are_copied_and_listed_without_a_transfer() {
    let (hq, _br) = xpair(small()).await;
    let src = make_file(&cwd(&hq), "in.bin", 3 * CHUNK + 9);
    hq.engine.dispatch(out_with("hq", "h1", cwd(&hq), &["in.bin"])).await.unwrap();
    until!(&[&hq.engine], || hq.fake.started.lock().unwrap().len() == 1);
    let v = views(&hq).await;
    assert_eq!(v.len(), 1);
    assert_eq!((v[0].xfer.status.as_str(), v[0].offset), ("complete", v[0].xfer.size()));
    assert_eq!(sha_of(Path::new(&v[0].xfer.path)), sha_of(&src));
    assert!(hq.net.chunks.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_upload_can_be_sent_with_a_dispatch() {
    let (hq, br) = xpair(small()).await;
    let ups = hq.engine.uploads().clone();
    let data: Vec<u8> = (0..5 * CHUNK + 3).map(|i| (i % 251) as u8).collect();
    let up = ups.create("报告 final.pdf", data.len() as u64, "", "k").await.unwrap();
    assert_eq!(up.upload.name, "报告 final.pdf", "Chinese letters and spaces are kept");
    let (mut f, _) = ups.begin_chunk(&up.upload.upload_id, 0).await.ok().unwrap();
    f.write_all(&data).await.unwrap();
    f.flush().await.unwrap();
    drop(f);
    ups.complete(&up.upload.upload_id).await.ok().unwrap();
    let mut o = out("br", "with an upload");
    o.request_id = Some("u1".into());
    o.uploads = vec![up.upload.upload_id.clone()];
    hq.engine.dispatch(o).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(std::fs::read(path).unwrap(), data);
    // An upload that is not finished cannot be sent.
    let open = ups.create("x.bin", 10, "", "").await.unwrap();
    let mut o = out("br", "unfinished");
    o.uploads = vec![open.upload.upload_id];
    assert!(hq.engine.dispatch(o).await.is_err());
}

#[tokio::test]
async fn an_upload_resumes_at_its_offset_and_checks_the_whole_file() {
    let (hq, _br) = xpair(small()).await;
    let ups: Uploads = Uploads::new(hq.db.clone(), &hq._dir.path().join("data"), small());
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 200) as u8).collect();
    let good = format!("{:x}", Sha256::digest(&data));
    let up = ups.create("a.bin", 1000, &good, "page-1").await.unwrap();
    let id = up.upload.upload_id.clone();
    let (mut f, _) = ups.begin_chunk(&id, 0).await.ok().unwrap();
    f.write_all(&data[..400]).await.unwrap();
    f.flush().await.unwrap();
    drop(f);
    // The page was reloaded: same key, same upload, and it says where it stands.
    let again = ups.create("a.bin", 1000, &good, "page-1").await.unwrap();
    assert_eq!((again.upload.upload_id.as_str(), again.offset), (id.as_str(), 400));
    assert!(matches!(ups.begin_chunk(&id, 0).await, Err(ChunkError::Offset(400))));
    assert!(matches!(ups.complete(&id).await, Err(ChunkError::Offset(400))), "not all of it yet");
    let (mut f, _) = ups.begin_chunk(&id, 400).await.ok().unwrap();
    f.write_all(&data[400..]).await.unwrap();
    f.flush().await.unwrap();
    drop(f);
    let done = ups.complete(&id).await.ok().unwrap();
    assert_eq!((done.upload.status.as_str(), done.offset), ("complete", 1000));
    assert_eq!(std::fs::read(ups.resolve(&id).await.unwrap().path).unwrap(), data);
    // A file that is not what the page promised is thrown away.
    let bad = ups.create("b.bin", 1000, &"0".repeat(64), "").await.unwrap();
    let (mut f, _) = ups.begin_chunk(&bad.upload.upload_id, 0).await.ok().unwrap();
    f.write_all(&data).await.unwrap();
    f.flush().await.unwrap();
    drop(f);
    assert!(matches!(ups.complete(&bad.upload.upload_id).await, Err(ChunkError::Other(_))));
    assert_eq!(ups.get(&bad.upload.upload_id).await.unwrap().unwrap().offset, 0);
    assert!(ups.create("c.bin", 1 << 40, "", "").await.is_err(), "over the size limit");
}

#[tokio::test]
async fn the_empty_file_and_the_row_counts_behave() {
    let (hq, br) = xpair(small()).await;
    std::fs::write(cwd(&hq).join("empty.txt"), b"").unwrap();
    hq.engine.dispatch(out_with("br", "z1", cwd(&hq), &["empty.txt"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    until!(&e, || br.fake.started.lock().unwrap().len() == 1);
    let rows = xs::for_request(&br.db, "z1").await.unwrap();
    assert_eq!((rows.len(), rows[0].status.as_str()), (1, "complete"));
}

/// A link of 50 KB/s, where one chunk takes longer than the stall: the
/// receiver must not rewind the sender over and over.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_link_does_not_make_the_receiver_rewind_again_and_again() {
    let limits = Limits { probe: 8 * 1024, ..small() };
    let (hq, br) = xpair(limits).await;
    let size = 5 * CHUNK + 777;
    let src = make_file(&cwd(&hq), "slow.bin", size);
    hq.net.bytes_per_sec.store(50_000, Ordering::SeqCst);
    hq.engine.dispatch(out_with("br", "s1", cwd(&hq), &["slow.bin"])).await.unwrap();
    let e = [&hq.engine, &br.engine];
    // Steady progress: the receiver's offset only goes up, and keeps going up.
    let started = std::time::Instant::now();
    let (mut last, mut last_at, mut worst_gap) = (0u64, started, Duration::ZERO);
    for _ in 0..2000 {
        if br.fake.started.lock().unwrap().len() == 1 {
            break;
        }
        tick(&e).await;
        let off = views_blocking(&br).first().map(|v| v.offset).unwrap_or(0);
        // (At the very end the partial file is moved into place, which reads as 0 for a moment.)
        let finishing = off == 0 && last + CHUNK as u64 >= size as u64;
        assert!(off >= last || finishing, "the receiver's offset went back from {last} to {off}");
        if finishing {
            continue;
        }
        if off > last {
            worst_gap = worst_gap.max(last_at.elapsed());
            (last, last_at) = (off, std::time::Instant::now());
        }
    }
    assert_eq!(br.fake.started.lock().unwrap().len(), 1, "the work did not start");
    // 50 KB/s: the file takes about as long as that rate says, not much longer.
    let secs = started.elapsed().as_secs_f64();
    assert!(secs < size as f64 / 50_000.0 * 1.5 + 2.0, "{secs} s");
    assert!(worst_gap < Duration::from_millis(2500), "no progress for {worst_gap:?}");
    // Every byte went over once: the offsets only ever go up.
    let offsets = hq.net.chunks.lock().unwrap().clone();
    assert!(offsets.windows(2).all(|w| w[0] < w[1]), "a chunk was sent twice: {offsets:?}");
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(sha_of(Path::new(path)), sha_of(&src));
}

#[tokio::test]
async fn a_late_write_from_a_dropped_request_cannot_shift_the_new_one() {
    let (hq, _br) = xpair(small()).await;
    let ups: Uploads = Uploads::new(hq.db.clone(), &hq._dir.path().join("data"), small());
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let good = format!("{:x}", Sha256::digest(&data));
    let up = ups.create("b.bin", 1000, &good, "page-2").await.unwrap();
    let id = up.upload.upload_id.clone();
    let (mut old, _) = ups.begin_chunk(&id, 0).await.ok().unwrap();
    old.write_all(&data[..300]).await.unwrap();
    old.flush().await.unwrap();
    // The page asks, is told 300, and starts a new piece ...
    let (mut new, _) = ups.begin_chunk(&id, 300).await.ok().unwrap();
    // ... while the old request's last write still lands.
    old.write_all(&data[300..500]).await.unwrap();
    old.flush().await.unwrap();
    drop(old);
    new.write_all(&data[300..]).await.unwrap();
    new.flush().await.unwrap();
    drop(new);
    ups.complete(&id).await.ok().unwrap();
    assert_eq!(std::fs::read(ups.resolve(&id).await.unwrap().path).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn hall_directory_excludes_the_local_branch_by_its_registered_id() {
    let (hq, branch) = xpair(small()).await;
    let (hall_id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    store::save_link(&branch.db, "ws://127.0.0.1:47700/relay/ws", &hall_id, &secret).await.unwrap();
    store::set_identity(&branch.db, "IntelMac", "branch").await.unwrap();

    let halls = branch.engine.halls().await.unwrap();
    let names: Vec<_> = halls.as_array().unwrap().iter().filter_map(|hall| hall["name"].as_str()).collect();
    assert_eq!(names, ["IntelMac", "hq"]);
}
