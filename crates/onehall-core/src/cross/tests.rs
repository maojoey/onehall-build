//! Rules of cross-hall work, with two halls joined by a loopback and a fake
//! runner in place of real agents.
use super::engine::{Engine, Net, Outgoing};
use super::model::*;
use super::runner::{End, RunState, Runner};
use super::store::{self, Intake};
use super::wire::Wire;
use super::{MAX_HOPS, RATE_LIMIT_PER_MINUTE};
use crate::error::HallError;
use crate::members::{hall_register_member_core, RegisterMemberDraft};
use async_trait::async_trait;
use onehall_store::testing::fresh_in_memory_db;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Fake {
    head: Mutex<Option<String>>,
    started: Mutex<Vec<(String, String, String)>>,
    tiers: Mutex<Vec<String>>,
    refuse_tier: AtomicBool,
    states: Mutex<HashMap<String, RunState>>,
    cancelled: Mutex<Vec<String>>,
    /// While set, `start` waits for `release`: a slow launch.
    hold_start: AtomicBool,
    release: tokio::sync::Notify,
    steer_ok: AtomicBool,
    busy: AtomicBool,
    steered: Mutex<Vec<String>>,
}
#[async_trait]
impl Runner for Fake {
    async fn head(&self) -> Result<Option<String>, HallError> {
        Ok(self.head.lock().unwrap().clone())
    }
    async fn start(&self, member: &str, title: &str, prompt: &str, tier: &str) -> Result<String, HallError> {
        if tier != "all" && self.refuse_tier.load(Ordering::SeqCst) {
            return Err(HallError::invalid_input("That member cannot run in this tier".to_owned()));
        }
        if self.hold_start.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        self.tiers.lock().unwrap().push(tier.into());
        let mut s = self.started.lock().unwrap();
        let id = format!("task-{}", s.len() + 1);
        s.push((id.clone(), member.into(), format!("{title}\n{prompt}")));
        Ok(id)
    }
    async fn state(&self, task: &str) -> Result<RunState, HallError> {
        Ok(self.states.lock().unwrap().get(task).cloned().unwrap_or(RunState::Running))
    }
    async fn cancel(&self, task: &str) -> Result<(), HallError> {
        self.cancelled.lock().unwrap().push(task.into());
        Ok(())
    }
    async fn member_busy(&self, _: &str) -> Result<bool, HallError> {
        Ok(self.busy.load(Ordering::SeqCst))
    }
    async fn steer(&self, task: &str, _: &str) -> Result<bool, HallError> {
        if self.steer_ok.load(Ordering::SeqCst) {
            self.steered.lock().unwrap().push(task.into());
        }
        Ok(self.steer_ok.load(Ordering::SeqCst))
    }
}

struct Loop {
    me: String,
    my_id: String,
    peers: Arc<Mutex<HashMap<String, Arc<Engine>>>>,
    down: AtomicBool,
    /// File chunks that may still pass before the link breaks (negative: no limit).
    chunk_budget: std::sync::atomic::AtomicI64,
    /// Offsets of the chunks that were delivered, in order.
    chunks: Mutex<Vec<u64>>,
    /// Wait this long before delivering each chunk (a slow link).
    chunk_delay_ms: std::sync::atomic::AtomicU64,
    /// A link of this many bytes a second: each chunk takes its size over it (0: unlimited).
    bytes_per_sec: std::sync::atomic::AtomicU64,
    link_free_at: Mutex<tokio::time::Instant>,
    /// Flip a byte in the next chunk that passes.
    corrupt_next: AtomicBool,
    /// Frames of file transfer reach the other hall in the order they were sent.
    order: tokio::sync::mpsc::UnboundedSender<(Arc<Engine>, Wire)>,
}
#[async_trait]
impl Net for Loop {
    async fn send(&self, mut w: Wire) -> Result<(), HallError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(HallError::network("link down"));
        }
        let to = if w.to == "@hq" { "hq".to_owned() } else { w.to.clone() };
        let target = self.peers.lock().unwrap().get(&to).cloned().ok_or_else(|| HallError::network("no such hall"))?;
        w.from = self.me.clone();
        w.from_id = self.my_id.clone();
        if let super::wire::Frame::XferChunk { offset, .. } = &w.frame {
            let left = self.chunk_budget.fetch_sub(1, Ordering::SeqCst);
            if left == 0 {
                // The link breaks here: this chunk and everything after is lost.
                self.down.store(true, Ordering::SeqCst);
                self.chunk_budget.store(-1, Ordering::SeqCst);
                return Err(HallError::network("link down"));
            }
            if left < 0 {
                self.chunk_budget.store(-1, Ordering::SeqCst);
            }
            self.chunks.lock().unwrap().push(*offset);
            if self.corrupt_next.swap(false, Ordering::SeqCst) {
                if let Some(b) = w.payload.first_mut() {
                    *b ^= 0xff;
                }
            }
            let ms = self.chunk_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let bps = self.bytes_per_sec.load(Ordering::SeqCst);
            if let Some(micros) = (w.payload.len() as u64 * 1_000_000).checked_div(bps) {
                // A link with a queue: sending returns at once, and the chunk
                // arrives when what is ahead of it has been carried.
                let at = {
                    let mut free = self.link_free_at.lock().unwrap();
                    let at = (*free).max(tokio::time::Instant::now()) + Duration::from_micros(micros);
                    *free = at;
                    at
                };
                let order = self.order.clone();
                tokio::spawn(async move {
                    tokio::time::sleep_until(at).await;
                    let _ = order.send((target, w));
                });
                return Ok(());
            }
        }
        if w.frame.is_xfer() {
            let _ = self.order.send((target, w));
        } else {
            tokio::spawn(async move { target.on_wire(w).await });
        }
        Ok(())
    }
    fn online(&self) -> Vec<String> {
        self.peers.lock().unwrap().keys().filter(|k| **k != self.me).cloned().collect()
    }
}

struct Hall {
    engine: Arc<Engine>,
    fake: Arc<Fake>,
    net: Arc<Loop>,
    db: DatabaseConnection,
    member: String,
    peers: Arc<Mutex<HashMap<String, Arc<Engine>>>>,
    _dir: tempfile::TempDir,
}

async fn hall(name: &str, role: &str, peers: &Arc<Mutex<HashMap<String, Arc<Engine>>>>) -> Hall {
    hall_with(name, role, peers, super::xfer::Limits::default()).await
}

async fn hall_with(name: &str, role: &str, peers: &Arc<Mutex<HashMap<String, Arc<Engine>>>>, limits: super::xfer::Limits) -> Hall {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_in_memory_db().await.conn;
    let my_id = store::set_identity(&db, name, role).await.unwrap().hall_id;
    let m = hall_register_member_core(
        &db,
        RegisterMemberDraft {
            name: format!("{name}-worker"),
            role: "worker".into(),
            cwd: dir.path().canonicalize().unwrap().to_string_lossy().into_owned(),
            assistant_uid: None,
            project_id: None,
            engine: Some("codex".into()),
        },
    )
    .await
    .unwrap();
    let member = serde_json::to_value(&m).unwrap()["memberId"].as_str().unwrap().to_owned();
    db.execute(Statement::from_string(DbBackend::Sqlite, format!("UPDATE hall_member SET enabled=1 WHERE member_id='{member}'"))).await.unwrap();
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(member.clone());
    let (order, mut ordered) = tokio::sync::mpsc::unbounded_channel::<(Arc<Engine>, Wire)>();
    tokio::spawn(async move {
        while let Some((engine, w)) = ordered.recv().await {
            engine.on_wire(w).await;
        }
    });
    let net = Arc::new(Loop {
        me: name.into(),
        my_id,
        peers: peers.clone(),
        down: AtomicBool::new(false),
        chunk_budget: std::sync::atomic::AtomicI64::new(-1),
        chunks: Mutex::new(vec![]),
        chunk_delay_ms: std::sync::atomic::AtomicU64::new(0),
        bytes_per_sec: std::sync::atomic::AtomicU64::new(0),
        link_free_at: Mutex::new(tokio::time::Instant::now()),
        corrupt_next: AtomicBool::new(false),
        order,
    });
    let engine = Engine::with_limits(db.clone(), fake.clone(), net.clone(), dir.path().join("data"), limits);
    peers.lock().unwrap().insert(name.into(), engine.clone());
    Hall { engine, fake, net, db, member, peers: peers.clone(), _dir: dir }
}

async fn pair() -> (Hall, Hall) {
    let peers = Arc::new(Mutex::new(HashMap::new()));
    (hall("hq", "hq", &peers).await, hall("br", "branch", &peers).await)
}

async fn settle(halls: &[&Hall]) {
    for _ in 0..12 {
        for h in halls {
            h.engine.tick().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn out(to: &str, title: &str) -> Outgoing {
    Outgoing {
        origin_member: "boss".into(),
        origin_session: None,
        origin_cwd: None,
        target_hall: to.into(),
        target_member: String::new(),
        mode: Mode::Queue,
        title: title.into(),
        body: "do it".into(),
        files: vec![],
        parent_item: None,
        request_id: None,
        uploads: vec![],
    }
}
fn env(from: &str, id: &str, hops: i64) -> Envelope {
    Envelope {
        request_id: id.into(),
        origin_hall: from.into(),
        origin_hall_id: String::new(),
        origin_member: "boss".into(),
        target_hall: String::new(),
        target_member: String::new(),
        hops,
        mode: Mode::Queue,
        title: "t".into(),
        body: "b".into(),
        files: vec![],
    }
}
async fn audit_has(db: &DatabaseConnection, decision: &str) -> bool {
    store::list_audit(db, None, 500).await.unwrap().iter().any(|a| a.decision == decision)
}

#[tokio::test]
async fn work_is_refused_without_a_grant_accepted_with_one_and_refused_after_revoke() {
    let (hq, br) = pair().await;
    let row = hq.engine.dispatch(out("br", "one")).await.unwrap();
    settle(&[&hq, &br]).await;
    let row = hq.engine.status(&row.request_id).await.unwrap();
    assert_eq!(row.status, "denied", "{row:?}");
    assert!(row.reason.contains("no_grant"));
    assert!(audit_has(&br.db, "denied_no_grant").await);

    let g = store::grant(&br.db, "hq", None, None).await.unwrap();
    let ok = hq.engine.dispatch(out("br", "two")).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status(&ok.request_id).await.unwrap().status, "running");
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);

    store::revoke(&br.db, &g.grant_id, g.revision).await.unwrap();
    let after = hq.engine.dispatch(out("br", "three")).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status(&after.request_id).await.unwrap().status, "denied");
}

#[tokio::test]
async fn a_grant_for_one_member_does_not_cover_another() {
    let (_hq, br) = pair().await;
    store::grant(&br.db, "hq", Some("alice"), None).await.unwrap();
    let mut e = env("hq", "r1", 1);
    e.origin_member = "alice".into();
    assert!(matches!(store::intake(&br.db, false, &e).await.unwrap(), Intake::Accepted(_)));
    let mut e = env("hq", "r2", 1);
    e.origin_member = "bob".into();
    assert!(matches!(store::intake(&br.db, false, &e).await.unwrap(), Intake::Denied { code: "no_grant", .. }));
}

#[tokio::test]
async fn more_than_three_hops_is_refused_by_sender_and_receiver() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    assert!(matches!(
        store::intake(&br.db, false, &env("hq", "h3", MAX_HOPS)).await.unwrap(),
        Intake::Accepted(_)
    ));
    assert!(matches!(
        store::intake(&br.db, false, &env("hq", "h4", MAX_HOPS + 1)).await.unwrap(),
        Intake::Denied { code: "hop_limit", .. }
    ));
    // The sender stops it too: a parent already at the limit cannot forward.
    let item = match store::intake(&hq.db, true, &env("hq", "p", MAX_HOPS)).await.unwrap() {
        Intake::Accepted(i) => i,
        other => panic!("{other:?}"),
    };
    let mut o = out("br", "forward");
    o.parent_item = Some(item.item_id);
    let row = hq.engine.dispatch(o).await.unwrap();
    assert_eq!(row.status, "denied");
    assert_eq!(row.hops, MAX_HOPS + 1);
    assert!(audit_has(&hq.db, "denied_hop_limit").await);
}

#[tokio::test]
async fn the_eleventh_request_in_a_minute_is_rate_limited_per_source() {
    let (_hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    for n in 0..RATE_LIMIT_PER_MINUTE {
        assert!(matches!(store::intake(&br.db, false, &env("hq", &format!("r{n}"), 1)).await.unwrap(), Intake::Accepted(_)));
    }
    assert!(matches!(
        store::intake(&br.db, false, &env("hq", "r-extra", 1)).await.unwrap(),
        Intake::Denied { code: "rate_limited", .. }
    ));
    // Another member of the same hall has its own count.
    let mut other = env("hq", "r-other", 1);
    other.origin_member = "someone-else".into();
    assert!(matches!(store::intake(&br.db, false, &other).await.unwrap(), Intake::Accepted(_)));
    assert!(audit_has(&br.db, "denied_rate_limit").await);
}

#[tokio::test]
async fn send_is_idempotent_by_request_id_and_a_duplicate_does_not_queue_twice() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "once");
    o.request_id = Some("req-1".into());
    hq.engine.dispatch(o).await.unwrap();
    let mut again = out("br", "once");
    again.request_id = Some("req-1".into());
    hq.engine.dispatch(again).await.unwrap();
    settle(&[&hq, &br]).await;
    // The same envelope arriving again at the receiver is a duplicate.
    assert!(matches!(store::intake(&br.db, false, &env("hq", "req-1", 1)).await.unwrap(), Intake::Duplicate(_)));
    assert_eq!(store::list_items(&br.db, false, 50).await.unwrap().len(), 1);
    assert_eq!(hq.engine.wait("req-1", Duration::from_millis(1)).await.unwrap().status, "running");
}

#[tokio::test]
async fn five_jobs_get_separate_runs_and_the_sixth_waits_for_a_slot() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    for n in 1..=6 {
        let mut o = out("br", &format!("job {n}"));
        o.request_id = Some(format!("j{n}"));
        hq.engine.dispatch(o).await.unwrap();
        settle(&[&hq, &br]).await;
    }
    assert_eq!(br.fake.started.lock().unwrap().len(), 5, "five separate runs");
    let items = store::list_items(&br.db, true, 10).await.unwrap();
    assert_eq!(items.iter().map(|i| i.status.as_str()).collect::<Vec<_>>(), ["running", "running", "running", "running", "running", "queued"]);
    // Finishing one task releases one slot.
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "ok".into() });
    settle(&[&hq, &br]).await;
    assert_eq!(br.fake.started.lock().unwrap().len(), 6);
    assert!(br.fake.started.lock().unwrap()[5].2.contains("job 6"));
    assert_eq!(hq.engine.status("j1").await.unwrap().status, "done");
    assert_eq!(hq.engine.status("j1").await.unwrap().result, "ok");
    hq.engine.cancel_sent("j3").await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.fake.cancelled.lock().unwrap().as_slice(), ["task-3"]);
    assert_eq!(hq.engine.status("j3").await.unwrap().status, "stopped_by_sender");
    for id in ["j2", "j4", "j5", "j6"] {
        assert_eq!(hq.engine.status(id).await.unwrap().status, "running");
    }
}

#[tokio::test]
async fn queue_edits_need_the_current_revision_and_moves_change_the_order() {
    let (_hq, br) = pair().await;
    let mut ids = vec![];
    for n in 0..3 {
        if let Intake::Accepted(i) = store::intake(&br.db, true, &env("br", &format!("q{n}"), 0)).await.unwrap() {
            ids.push(i);
        }
    }
    let moved = store::move_item(&br.db, &ids[2].item_id, ids[2].revision, 0).await.unwrap();
    assert_eq!(moved[0].item_id, ids[2].item_id);
    // The old revision is stale now.
    assert!(store::move_item(&br.db, &ids[2].item_id, ids[2].revision, 1).await.is_err());
    let edited = store::edit_item(&br.db, &ids[0].item_id, ids[0].revision, "new title", "new body").await.unwrap();
    assert_eq!(edited.title, "new title");
    assert!(store::edit_item(&br.db, &ids[0].item_id, ids[0].revision, "x", "y").await.is_err());
    let paused = store::set_item_paused(&br.db, &ids[1].item_id, ids[1].revision, true).await.unwrap();
    assert_eq!(paused.status, "paused");
    // A paused item is not started; the others start independently.
    br.engine.tick().await.unwrap();
    let started = br.fake.started.lock().unwrap().clone();
    assert_eq!(started.len(), 2);
    assert!(started[0].2.contains("b"), "{started:?}");
    let resumed = store::set_item_paused(&br.db, &ids[1].item_id, paused.revision, false).await.unwrap();
    assert_eq!(resumed.status, "queued");
    let current = store::get_item(&br.db, &ids[0].item_id).await.unwrap();
    assert!(current.revision > edited.revision);
    let cancelled = br.engine.owner_cancel(&ids[0].item_id, current.revision).await.unwrap();
    assert_eq!(cancelled.status, "cancelled");
}

#[tokio::test]
async fn a_paused_queue_starts_nothing() {
    let (_hq, br) = pair().await;
    store::intake(&br.db, true, &env("br", "p1", 0)).await.unwrap();
    store::set_queue_paused(&br.db, true).await.unwrap();
    br.engine.tick().await.unwrap();
    assert!(br.fake.started.lock().unwrap().is_empty());
    store::set_queue_paused(&br.db, false).await.unwrap();
    br.engine.tick().await.unwrap();
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_sender_can_stop_running_work_and_the_receiver_says_so() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "long");
    o.request_id = Some("stop-me".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);

    hq.engine.cancel_sent("stop-me").await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.fake.cancelled.lock().unwrap().as_slice(), ["task-1"]);
    let row = hq.engine.status("stop-me").await.unwrap();
    assert_eq!(row.status, "stopped_by_sender");
    assert!(row.result.contains("已被发出方停止"), "{row:?}");
    let items = store::list_items(&br.db, false, 5).await.unwrap();
    assert_eq!(items[0].status, "stopped_by_sender");
    // A late finish of the run changes nothing.
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "late".into() });
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("stop-me").await.unwrap().status, "stopped_by_sender");
}

#[tokio::test]
async fn stopping_work_also_stops_what_it_sent_on() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    store::grant(&hq.db, "br", None, None).await.unwrap();
    let mut o = out("br", "parent");
    o.request_id = Some("parent".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    let parent = store::item_by_request(&br.db, "hq", "parent").await.unwrap().unwrap();
    // The branch head splits the work to a local member.
    let mut child = out("", "child");
    child.target_member = "br-worker".to_string();
    child.parent_item = Some(parent.item_id.clone());
    child.request_id = Some("child".into());
    br.engine.dispatch(child).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.engine.status("child").await.unwrap().status, "running", "the child gets its own slot");
    hq.engine.cancel_sent("parent").await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.engine.status("child").await.unwrap().status, "stopped_by_sender");
}

#[tokio::test]
async fn steer_joins_a_running_turn_and_queue_never_does() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    br.fake.steer_ok.store(true, Ordering::SeqCst);
    let mut a = out("br", "main");
    a.request_id = Some("a".into());
    hq.engine.dispatch(a).await.unwrap();
    settle(&[&hq, &br]).await;
    let mut q = out("br", "later");
    q.request_id = Some("q".into());
    hq.engine.dispatch(q).await.unwrap();
    let mut s = out("br", "also");
    s.request_id = Some("s".into());
    s.mode = Mode::Steer;
    hq.engine.dispatch(s).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("q").await.unwrap().status, "running", "ordinary dispatch starts a separate run");
    assert_eq!(hq.engine.status("s").await.unwrap().status, "steered");
    assert_eq!(br.fake.steered.lock().unwrap().as_slice(), ["task-1"]);
    assert_eq!(br.fake.started.lock().unwrap().len(), 2, "the steer did not create another run");
}

#[tokio::test]
async fn steer_with_nothing_running_waits_like_any_other_work() {
    let (_hq, br) = pair().await;
    br.fake.steer_ok.store(true, Ordering::SeqCst);
    let mut e = env("br", "only", 0);
    e.mode = Mode::Steer;
    store::intake(&br.db, true, &e).await.unwrap();
    br.engine.tick().await.unwrap();
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);
    assert!(br.fake.steered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restart_marks_running_work_interrupted_and_runs_nothing_again() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "mid");
    o.request_id = Some("mid".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);
    assert_eq!(br.engine.recover().await.unwrap(), 1);
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("mid").await.unwrap().status, "interrupted");
    assert_eq!(br.fake.started.lock().unwrap().len(), 1, "never rerun");
    assert_eq!(br.fake.cancelled.lock().unwrap().as_slice(), ["task-1"]);
}

#[tokio::test]
async fn timeout_and_owner_waits_are_reported_as_their_own_end() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    for (id, end, status) in [("t1", End::TimedOut, "timed_out"), ("t2", End::NeedsOwner, "failed")] {
        let mut o = out("br", id);
        o.request_id = Some(id.into());
        hq.engine.dispatch(o).await.unwrap();
        settle(&[&hq, &br]).await;
        let task = format!("task-{}", br.fake.started.lock().unwrap().len());
        br.fake.states.lock().unwrap().insert(task, RunState::Ended { end, text: "why".into() });
        settle(&[&hq, &br]).await;
        assert_eq!(hq.engine.status(id).await.unwrap().status, status);
    }
}

#[tokio::test]
async fn results_and_files_travel_back_and_are_saved_on_the_sender() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "make a file");
    o.request_id = Some("f1".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    let item = store::item_by_request(&br.db, "hq", "f1").await.unwrap().unwrap();
    let cwd = br._dir.path().canonicalize().unwrap();
    std::fs::write(cwd.join("report.txt"), "hello from br").unwrap();
    br.engine.reply(&item.item_id, "see the file", &["report.txt".into()], &cwd).await.unwrap();
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "ignored".into() });
    settle(&[&hq, &br]).await;
    let row = hq.engine.status("f1").await.unwrap();
    assert_eq!((row.status.as_str(), row.result.as_str()), ("done", "see the file"));
    let refs: Vec<FileRef> = serde_json::from_str(&row.result_files).unwrap();
    assert_eq!(std::fs::read_to_string(&refs[0].path).unwrap(), "hello from br");
}

#[tokio::test]
async fn files_sent_with_a_dispatch_arrive_in_the_prompt() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let cwd = hq._dir.path().canonicalize().unwrap();
    std::fs::write(cwd.join("in.txt"), "payload").unwrap();
    let mut o = out("br", "with file");
    o.origin_cwd = Some(cwd);
    o.files = vec!["in.txt".into()];
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    let prompt = br.fake.started.lock().unwrap()[0].2.clone();
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ").to_owned();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "payload");
}

#[tokio::test]
async fn a_file_outside_the_working_directory_is_not_sent() {
    let (hq, _br) = pair().await;
    let cwd = hq._dir.path().canonicalize().unwrap();
    let mut o = out("br", "escape");
    o.origin_cwd = Some(cwd);
    o.files = vec!["/etc/hosts".into()];
    assert!(hq.engine.dispatch(o).await.is_err());
}

#[tokio::test]
async fn a_down_link_keeps_the_dispatch_and_sends_it_when_back() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    hq.net.down.store(true, Ordering::SeqCst);
    let mut o = out("br", "later");
    o.request_id = Some("late".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("late").await.unwrap().status, "sending");
    hq.net.down.store(false, Ordering::SeqCst);
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("late").await.unwrap().status, "running");
}

#[tokio::test]
async fn same_hall_work_goes_through_the_queue_without_grant_or_rate_limit() {
    let (_hq, br) = pair().await;
    for n in 0..(RATE_LIMIT_PER_MINUTE + 2) {
        let mut o = out("", &format!("local {n}"));
        o.request_id = Some(format!("l{n}"));
        let row = br.engine.dispatch(o).await.unwrap();
        assert_eq!(row.status, "queued");
    }
    br.engine.tick().await.unwrap();
    assert_eq!(br.engine.status("l0").await.unwrap().status, "running");
    let _ = &br.member;
}

#[tokio::test]
async fn the_audit_records_each_decision_and_can_be_filtered_by_request() {
    let (hq, br) = pair().await;
    let row = hq.engine.dispatch(out("br", "x")).await.unwrap();
    settle(&[&hq, &br]).await;
    let sender = store::list_audit(&hq.db, Some(&row.request_id), 10).await.unwrap();
    assert!(sender.iter().any(|a| a.direction == "out" && a.decision == "sent"));
    let receiver = store::list_audit(&br.db, Some(&row.request_id), 10).await.unwrap();
    assert!(receiver.iter().any(|a| a.direction == "in" && a.decision == "denied_no_grant" && a.origin_hall == "hq"));
}

#[tokio::test]
async fn a_forged_update_from_another_hall_is_ignored() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "real");
    o.request_id = Some("real".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    hq.engine
        .on_wire(Wire {
            from: "evil".into(),
            from_id: String::new(),
            to: "hq".into(),
            frame: super::wire::Frame::Update { request_id: "real".into(), status: "done".into(), result: "pwned".into(), files: vec![] },
            payload: vec![],
        })
        .await;
    assert_eq!(hq.engine.status("real").await.unwrap().status, "running");
}

#[tokio::test]
async fn peers_authenticate_by_secret_and_a_disabled_peer_cannot() {
    let db = fresh_in_memory_db().await.conn;
    store::set_identity(&db, "hq", "hq").await.unwrap();
    let (id, secret) = store::register_peer(&db, "branch-1").await.unwrap();
    assert_eq!(store::authenticate_peer(&db, &id, &secret).await.unwrap(), Some((id.clone(), "branch-1".to_owned())));
    assert!(store::authenticate_peer(&db, &id, "wrong").await.unwrap().is_none());
    store::set_peer_enabled(&db, &id, false).await.unwrap();
    assert!(store::authenticate_peer(&db, &id, &secret).await.unwrap().is_none());
    assert!(store::register_peer(&db, "hq").await.is_err(), "its own name");
}

#[tokio::test]
async fn a_rotated_secret_replaces_the_old_one_and_a_removed_peer_loses_its_grants() {
    let db = fresh_in_memory_db().await.conn;
    store::set_identity(&db, "hq", "hq").await.unwrap();
    let (id, old) = store::register_peer(&db, "win").await.unwrap();
    store::grant(&db, "win", Some("*"), None).await.unwrap();
    let new = store::rotate_peer_secret(&db, &id).await.unwrap();
    assert!(store::authenticate_peer(&db, &id, &old).await.unwrap().is_none(), "the old secret is dead");
    assert!(store::authenticate_peer(&db, &id, &new).await.unwrap().is_some());
    assert!(store::rotate_peer_secret(&db, "nope").await.is_err());
    assert_eq!(store::remove_peer(&db, &id).await.unwrap(), "win");
    assert!(store::authenticate_peer(&db, &id, &new).await.unwrap().is_none());
    assert!(store::list_peers(&db).await.unwrap().is_empty());
    assert!(store::list_grants(&db).await.unwrap().iter().all(|g| g.revoked_at.is_some()), "its grants are revoked");
    assert!(store::remove_peer(&db, &id).await.is_err());
    // The name can be registered again, with a new id and secret.
    let (id2, _) = store::register_peer(&db, "win").await.unwrap();
    assert_ne!(id, id2);
}

#[tokio::test]
async fn nothing_starts_on_a_member_whose_last_run_is_still_winding_down() {
    let (_hq, br) = pair().await;
    store::intake(&br.db, true, &env("br", "w1", 0)).await.unwrap();
    br.fake.busy.store(true, Ordering::SeqCst);
    br.engine.tick().await.unwrap();
    assert!(br.fake.started.lock().unwrap().is_empty());
    br.fake.busy.store(false, Ordering::SeqCst);
    br.engine.tick().await.unwrap();
    assert_eq!(br.fake.started.lock().unwrap().len(), 1);
}

// ------------------------------------------------- P5: grants by id, tiers

fn env_from(name: &str, id: &str, req: &str) -> Envelope {
    let mut e = env(name, req, 1);
    e.origin_hall_id = id.into();
    e
}

#[tokio::test]
async fn a_grant_carries_its_tier_to_the_queue_item_and_the_start() {
    let (hq, br) = pair().await;
    // Default is `all`.
    let g = store::grant(&br.db, "hq", None, None).await.unwrap();
    assert_eq!(g.tier, "all");
    let row = hq.engine.dispatch(out("br", "one")).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status(&row.request_id).await.unwrap().status, "running");
    assert_eq!(br.fake.tiers.lock().unwrap().clone(), vec!["all"]);

    // Granting again changes the tier (and counts as a new revision).
    let g2 = store::grant(&br.db, "hq", None, Some("workspace")).await.unwrap();
    assert_eq!((g2.grant_id.as_str(), g2.tier.as_str(), g2.revision), (g.grant_id.as_str(), "workspace", g.revision + 1));
    br.fake.states.lock().unwrap().insert("task-1".into(), RunState::Ended { end: End::Done, text: "ok".into() });
    let row = hq.engine.dispatch(out("br", "two")).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status(&row.request_id).await.unwrap().status, "running");
    assert_eq!(br.fake.tiers.lock().unwrap().clone(), vec!["all", "workspace"]);
    let items = store::list_items(&br.db, false, 10).await.unwrap();
    assert!(items.iter().any(|i| i.tier == "workspace"));
    assert!(store::grant(&br.db, "hq", None, Some("read_only")).await.is_err(), "only all and workspace exist");
}

#[tokio::test]
async fn a_members_own_grant_beats_the_hall_wide_one() {
    let (_hq, br) = pair().await;
    store::grant(&br.db, "hq", None, Some("all")).await.unwrap();
    store::grant(&br.db, "hq", Some("alice"), Some("workspace")).await.unwrap();
    let mut e = env("hq", "m1", 1);
    e.origin_member = "alice".into();
    let Intake::Accepted(item) = store::intake(&br.db, false, &e).await.unwrap() else { panic!() };
    assert_eq!(item.tier, "workspace");
    let Intake::Accepted(item) = store::intake(&br.db, false, &env("hq", "m2", 1)).await.unwrap() else { panic!() };
    assert_eq!(item.tier, "all");
}

#[tokio::test]
async fn a_member_that_cannot_honour_the_tier_fails_the_item_and_never_runs_wider() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, Some("workspace")).await.unwrap();
    br.fake.refuse_tier.store(true, Ordering::SeqCst);
    let row = hq.engine.dispatch(out("br", "x")).await.unwrap();
    settle(&[&hq, &br]).await;
    let row = hq.engine.status(&row.request_id).await.unwrap();
    assert_eq!(row.status, "failed", "{row:?}");
    assert!(row.result.contains("无法开始"));
    assert!(br.fake.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_grant_made_by_name_is_adopted_by_id_and_survives_a_rename() {
    let (hq, br) = pair().await;
    // Made by name: the id of `hq` is not known to `br` yet.
    let g = store::grant(&br.db, "hq", None, None).await.unwrap();
    assert_eq!(g.hall_key, "name:hq");
    let a = hq.engine.dispatch(out("br", "first")).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status(&a.request_id).await.unwrap().status, "running");
    let hq_id = store::identity(&hq.db).await.unwrap().unwrap().hall_id;
    let grants = store::list_grants(&br.db).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].hall_key, hq_id, "now keyed by id");

    // The hall renames itself; the grant still applies and its label follows.
    store::set_identity(&hq.db, "headquarters", "hq").await.unwrap();
    // The receiver sees the new name with the same id.
    let e = env_from("headquarters", &hq_id, "after-rename");
    assert!(matches!(store::intake(&br.db, false, &e).await.unwrap(), Intake::Accepted(_)));
    let grants = store::list_grants(&br.db).await.unwrap();
    assert_eq!((grants[0].hall_key.as_str(), grants[0].origin_hall.as_str()), (hq_id.as_str(), "headquarters"));
    assert_eq!(grants.len(), 1, "no second grant appeared");
}

#[tokio::test]
async fn another_hall_taking_a_granted_name_does_not_inherit_the_grant() {
    let (_hq, br) = pair().await;
    store::learn_hall(&br.db, "id-a", "alpha").await.unwrap();
    store::grant(&br.db, "id-a", None, None).await.unwrap();
    // `alpha` renames; a different hall now calls itself `alpha`.
    store::learn_hall(&br.db, "id-a", "alpha-2").await.unwrap();
    let imposter = env_from("alpha", "id-z", "i1");
    assert!(matches!(store::intake(&br.db, false, &imposter).await.unwrap(), Intake::Denied { code: "no_grant", .. }));
    let real = env_from("alpha-2", "id-a", "i2");
    assert!(matches!(store::intake(&br.db, false, &real).await.unwrap(), Intake::Accepted(_)));
}

#[tokio::test]
async fn renaming_a_registered_branch_keeps_its_grants() {
    let db = fresh_in_memory_db().await.conn;
    store::set_identity(&db, "hq", "hq").await.unwrap();
    let (id, _) = store::register_peer(&db, "br2").await.unwrap();
    store::grant(&db, "br2", None, Some("workspace")).await.unwrap();
    let g = &store::list_grants(&db).await.unwrap()[0];
    assert_eq!(g.hall_key, id, "a registered branch is known by id at once");
    store::rename_peer(&db, &id, "branch-two").await.unwrap();
    let g = &store::list_grants(&db).await.unwrap()[0];
    assert_eq!((g.hall_key.as_str(), g.origin_hall.as_str(), g.tier.as_str()), (id.as_str(), "branch-two", "workspace"));
    let e = env_from("branch-two", &id, "r1");
    let Intake::Accepted(item) = store::intake(&db, false, &e).await.unwrap() else { panic!() };
    assert_eq!(item.tier, "workspace");
    assert!(store::rename_peer(&db, &id, "hq").await.is_err(), "its own name");
}

/// The plan of cross-hall work below `all` carries the tier and its mode, so
/// the run is held to it; work with no record keeps the default.
#[tokio::test]
async fn the_review_plan_of_workspace_work_runs_in_workspace_write() {
    use crate::{
        members::tests::members_tests::server,
        tasks::{create_task, review, tasks_tests::fixture, CreateTaskDraft, TaskPurpose},
    };
    let dir = tempfile::tempdir().unwrap();
    let db = onehall_store::testing::fresh_disk_db(dir.path()).await;
    let conn = db.conn.clone();
    let api = server(db, dir.path());
    let (member, snapshot) = fixture(&api, dir.path(), "tiered").await;
    let make = |n: &str| CreateTaskDraft {
        submission_id: uuid::Uuid::new_v4().to_string(),
        member_id: member["memberId"].as_str().unwrap().to_owned(),
        snapshot_id: snapshot["snapshotId"].as_str().unwrap().to_owned(),
        project_id: None,
        purpose: TaskPurpose::Work,
        title: n.into(),
        description: "d".into(),
    };
    let plain = create_task(&conn, make("plain")).await.unwrap();
    assert_eq!(review::preview(&conn, &plain.task_id).await.unwrap().intake_tier, None);
    let tiered = create_task(&conn, make("tiered")).await.unwrap();
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        format!("INSERT INTO hall_cross_run_tier(task_id,tier) VALUES('{}','workspace')", tiered.task_id),
    ))
    .await
    .unwrap();
    let plan = review::preview(&conn, &tiered.task_id).await.unwrap();
    assert_eq!(plan.intake_tier.as_deref(), Some("workspace"));
    assert_eq!(plan.mode, "workspace-write");
    // Claude members cannot be held to this tier.
    assert!(crate::members::launch::tier_mode("claude_code", "workspace").is_err());
    assert_eq!(crate::members::launch::tier_mode("claude_code", "all").unwrap(), "bypassPermissions");
    assert_eq!(crate::members::launch::tier_mode("codex", "all").unwrap(), "agent-full-access");
}

// ---------------------------------------------- P5: the P4 "queued" anomaly

/// P4 acceptance saw a sender read `queued` for work that was already running.
/// Frames are handled by independent tasks, so the ack of the dispatch and the
/// running update can arrive in either order; the sender's view must never go
/// back from `running` to `queued`, and must reach `running`.
#[tokio::test]
async fn the_senders_view_never_goes_back_from_running_to_queued() {
    for round in 0..25 {
        let (hq, br) = pair().await;
        store::grant(&br.db, "hq", None, None).await.unwrap();
        let id = format!("order-{round}");
        let mut o = out("br", "x");
        o.request_id = Some(id.clone());
        hq.engine.dispatch(o).await.unwrap();
        let mut seen_running = false;
        for _ in 0..30 {
            br.engine.tick().await.unwrap();
            hq.engine.tick().await.unwrap();
            let s = hq.engine.status(&id).await.unwrap().status;
            assert!(!(seen_running && s == "queued"), "round {round}: went back to queued");
            seen_running |= s == "running";
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(seen_running, "round {round}: the sender never learned it was running");
    }
}

/// The same reorder, forced: the running update reaches the sender before the
/// ack of the dispatch does.
#[tokio::test]
async fn a_late_ack_does_not_undo_a_running_update() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    let mut o = out("br", "x");
    o.request_id = Some("late".into());
    hq.engine.dispatch(o).await.unwrap();
    settle(&[&hq, &br]).await;
    assert_eq!(hq.engine.status("late").await.unwrap().status, "running");
    let br_id = store::identity(&br.db).await.unwrap().unwrap().hall_id;
    hq.engine
        .on_wire(Wire {
            from: "br".into(),
            from_id: br_id.clone(),
            to: "hq".into(),
            frame: super::wire::Frame::DispatchAck { request_id: "late".into(), ack: super::wire::Ack::Accepted { status: "queued".into() } },
            payload: vec![],
        })
        .await;
    hq.engine
        .on_wire(Wire {
            from: "br".into(),
            from_id: br_id,
            to: "hq".into(),
            frame: super::wire::Frame::DispatchAck { request_id: "late".into(), ack: super::wire::Ack::Duplicate { status: "queued".into() } },
            payload: vec![],
        })
        .await;
    assert_eq!(hq.engine.status("late").await.unwrap().status, "running");
}

/// A launch can take long. The item is `running` from the moment it is taken,
/// so the sender is not told "queued" about work that is starting, and a stop
/// during the launch ends the task as soon as it exists.
#[tokio::test]
async fn work_is_running_while_it_launches_and_a_stop_in_that_window_holds() {
    let (hq, br) = pair().await;
    store::grant(&br.db, "hq", None, None).await.unwrap();
    br.fake.hold_start.store(true, Ordering::SeqCst);
    let mut o = out("br", "slow");
    o.request_id = Some("slow-1".into());
    hq.engine.dispatch(o).await.unwrap();
    for _ in 0..100 {
        if !store::list_items(&br.db, true, 10).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // `br`'s tick is stuck in the launch; its frames are still handled.
    let br_engine = br.engine.clone();
    let launching = tokio::spawn(async move { br_engine.tick().await });
    for _ in 0..40 {
        hq.engine.tick().await.unwrap();
        if hq.engine.status("slow-1").await.unwrap().status == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(hq.engine.status("slow-1").await.unwrap().status, "running", "not `queued` while launching");
    let item = store::list_items(&br.db, true, 10).await.unwrap().remove(0);
    assert!(item.task_id.is_none(), "the task does not exist yet");
    // The sender stops it during the launch.
    hq.engine.cancel_sent("slow-1").await.unwrap();
    for _ in 0..40 {
        hq.engine.tick().await.unwrap();
        if hq.engine.status("slow-1").await.unwrap().status == "stopped_by_sender" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(hq.engine.status("slow-1").await.unwrap().status, "stopped_by_sender");
    // The launch ends; its task is ended at once and the item stays stopped.
    br.fake.release.notify_one();
    launching.await.unwrap().unwrap();
    assert_eq!(br.fake.cancelled.lock().unwrap().clone(), vec!["task-1"]);
    let item = store::get_item(&br.db, &item.item_id).await.unwrap();
    assert_eq!((item.status.as_str(), item.task_id.as_deref()), ("stopped_by_sender", None));
}

/// An ack of the first update must not hide the second: a start that fails
/// right after it began sends `running` and then `failed`; the ack of
/// `running` can arrive after the item became `failed`.
#[tokio::test]
async fn an_ack_of_an_older_update_does_not_hide_a_newer_one() {
    let (_hq, br) = pair().await;
    let Intake::Accepted(item) = store::intake(&br.db, true, &env("br", "ack-1", 0)).await.unwrap() else { panic!() };
    assert!(store::claim_item(&br.db, &item.item_id, "worker").await.unwrap());
    store::finish_item(&br.db, &item.item_id, &["running"], "failed", "boom", "[]").await.unwrap();
    // The sender's ack of the earlier `running` update arrives now.
    store::ack_update(&br.db, "br", "ack-1", "running").await.unwrap();
    assert_eq!(store::unacked_updates(&br.db).await.unwrap().len(), 1, "the failure is still to be told");
    store::ack_update(&br.db, "br", "ack-1", "failed").await.unwrap();
    assert!(store::unacked_updates(&br.db).await.unwrap().is_empty());
}

#[path = "xfer_tests.rs"]
mod xfer;

#[tokio::test]
async fn default_route_prefers_the_head_and_skips_disabled_members() {
    use crate::{members::tests::members_tests::server, tasks::tasks_tests::fixture};
    let dir = tempfile::tempdir().unwrap();
    let db = onehall_store::testing::fresh_disk_db(dir.path()).await;
    let conn = db.conn.clone();
    let api = server(db, dir.path());
    let (first, _) = fixture(&api, dir.path(), "first").await;
    let (second, _) = fixture(&api, dir.path(), "second").await;
    let first = first["memberId"].as_str().unwrap();
    let second = second["memberId"].as_str().unwrap();
    conn.execute_unprepared("UPDATE hall_member SET enabled=1").await.unwrap();
    assert_eq!(store::default_worker(&conn).await.unwrap().as_deref(), Some(first));
    conn.execute(Statement::from_sql_and_values(DbBackend::Sqlite,
        "UPDATE hall_role_binding SET member_id=? WHERE role='pm'", vec![second.into()])).await.unwrap();
    assert_eq!(store::default_worker(&conn).await.unwrap().as_deref(), Some(second));
    conn.execute(Statement::from_sql_and_values(DbBackend::Sqlite,
        "UPDATE hall_member SET enabled=0 WHERE member_id=?", vec![second.into()])).await.unwrap();
    assert_eq!(store::default_worker(&conn).await.unwrap().as_deref(), Some(first));
    conn.execute_unprepared("UPDATE hall_member SET enabled=0").await.unwrap();
    assert_eq!(store::default_worker(&conn).await.unwrap(), None);
}
