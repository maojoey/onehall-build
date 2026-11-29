//! Resumable file transfer between halls.
//!
//! A dispatch (or a reply) carries only what each file is: id, name, size,
//! sha256. The receiver then pulls the bytes over the same link:
//!
//! ```text
//! receiver                                   sender
//!   XferWant{offset, window, resync} ------>
//!                                    <------ XferChunk{offset} + bytes   (up to `window` bytes ahead)
//!   XferWant{offset', window}        ------>                            (credit, as it writes)
//!                                    ...
//!   XferDone{complete|failed}        <------ (receiver says it to the sender)
//! ```
//!
//! * How much has arrived is the length of the partial file on disk; the
//!   sender keeps nothing but the path. After a drop, a restart of either side
//!   or a lost frame the receiver asks again from its own length (`resync`).
//! * `window` is the flow control: at most that many bytes are in flight, so
//!   a slow link never builds a queue, and chunk frames go behind control
//!   frames in the relay.
//! * At the end the receiver checks sha256. A mismatch throws the partial
//!   file away and starts once more from zero; a second mismatch fails the
//!   file with that reason.
//! * Stopping a request cancels its transfers at both ends; a transfer nobody
//!   has touched for `partial_ttl` is failed and its partial file removed.
use super::{
    engine::Net,
    files::{dir_for, hash_file, Source},
    model::{FileMeta, FileRef},
    store::{self, now, Audit},
    wire::{Frame, Wire},
    xfer_store::{self as xs, Xfer},
};
use crate::error::HallError;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use sea_orm::DatabaseConnection;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    io::SeekFrom,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, Notify},
};

#[derive(Clone, Debug)]
pub struct Limits {
    /// The largest file one transfer may carry.
    pub max_file_bytes: u64,
    pub max_files: usize,
    /// Bytes per chunk frame.
    pub chunk: usize,
    /// Bytes the sender may have in flight beyond what the receiver holds.
    pub window: u64,
    /// An open transfer or upload nobody touched for this long is dropped.
    pub partial_ttl: Duration,
    /// How long a receiver waits for progress before asking again. On a slow
    /// link the wait grows to four times what a chunk is measured to take.
    pub stall: Duration,
    /// The first window a receiver grants, which doubles with every credit up
    /// to `window`. Small, so the first chunks measure the link before a big
    /// one is committed to it. 0: start at `window`.
    pub probe: u64,
}

/// The longest a receiver waits for a chunk before it asks again, however slow
/// the link has measured.
const STALL_CAP: Duration = Duration::from_secs(300);

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024 * 1024,
            max_files: 32,
            chunk: 1024 * 1024,
            window: 8 * 1024 * 1024,
            partial_ttl: Duration::from_secs(24 * 3600),
            stall: Duration::from_secs(15),
            probe: 64 * 1024,
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok().filter(|n| *n > 0)
}

impl Limits {
    /// Defaults, adjusted by `ONEHALL_XFER_MAX_BYTES`, `ONEHALL_XFER_MAX_FILES`,
    /// `ONEHALL_XFER_CHUNK_BYTES`, `ONEHALL_XFER_WINDOW_BYTES`,
    /// `ONEHALL_XFER_PARTIAL_TTL_SECS`, `ONEHALL_XFER_STALL_SECS` and
    /// `ONEHALL_XFER_PROBE_BYTES`.
    pub fn from_env() -> Self {
        let mut l = Self::default();
        if let Some(v) = env_u64("ONEHALL_XFER_MAX_BYTES") {
            l.max_file_bytes = v;
        }
        if let Some(v) = env_u64("ONEHALL_XFER_MAX_FILES") {
            l.max_files = v as usize;
        }
        if let Some(v) = env_u64("ONEHALL_XFER_CHUNK_BYTES") {
            l.chunk = (v as usize).clamp(4096, 16 * 1024 * 1024);
        }
        if let Some(v) = env_u64("ONEHALL_XFER_WINDOW_BYTES") {
            l.window = v;
        }
        if let Some(v) = env_u64("ONEHALL_XFER_PARTIAL_TTL_SECS") {
            l.partial_ttl = Duration::from_secs(v);
        }
        if let Some(v) = env_u64("ONEHALL_XFER_STALL_SECS") {
            l.stall = Duration::from_secs(v);
        }
        if let Ok(v) = std::env::var("ONEHALL_XFER_PROBE_BYTES") {
            if let Ok(v) = v.trim().parse() {
                l.probe = v;
            }
        }
        l.window = l.window.max(l.chunk as u64);
        l
    }

    fn first_window(&self) -> u64 {
        if self.probe == 0 {
            self.window
        } else {
            self.probe.min(self.window)
        }
    }
}

/// A transfer as a screen shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XferView {
    #[serde(flatten)]
    pub xfer: Xfer,
    /// Bytes the receiving end holds.
    pub offset: u64,
}

fn valid_xfer_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}
fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn component(raw: &str) -> String {
    raw.chars().map(|c| if c.is_ascii_alphanumeric() || "-_".contains(c) { c } else { '_' }).collect()
}
fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// What a sender keeps for the file it is sending right now.
pub(super) const SENDER_STOPPED: &str = "发出方已停止";

struct Pump {
    st: StdMutex<PumpState>,
    wake: Notify,
}
struct PumpState {
    sent: u64,
    /// Offsets below this may be sent.
    limit: u64,
    stopped: bool,
    exited: bool,
    /// The last rewind: its offset and when. Twin resyncs are one.
    rewound: Option<(u64, Instant)>,
}

struct RecvState {
    last_progress: Instant,
    last_want: Instant,
    last_touch: Instant,
    /// The offset the sender was last allowed to go on from.
    granted: u64,
    /// The window the sender is given; doubles with each credit.
    win: u64,
    /// Measured bytes per second, never raised by one fast sample (0: unknown).
    rate: f64,
}

impl RecvState {
    fn new(granted: u64, touched: Instant, win: u64) -> Self {
        let now = Instant::now();
        Self { last_progress: now, last_want: now, last_touch: touched, granted, win, rate: 0.0 }
    }
}

pub struct Xfers {
    db: DatabaseConnection,
    net: Arc<dyn Net>,
    data_dir: PathBuf,
    pub limits: Limits,
    hq_name: Arc<StdMutex<Option<String>>>,
    pumps: StdMutex<HashMap<String, Arc<Pump>>>,
    recv: StdMutex<HashMap<String, RecvState>>,
    /// What the receiving end said it holds, for sends (screens only).
    confirmed: StdMutex<HashMap<String, u64>>,
    locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    verifying: StdMutex<HashSet<String>>,
    resyncs_sent: std::sync::atomic::AtomicU64,
    rewinds_done: std::sync::atomic::AtomicU64,
}

fn key(x: &Xfer) -> String {
    format!("{}|{}|{}", x.xfer_id, x.direction, x.peer)
}

impl Xfers {
    pub fn new(
        db: DatabaseConnection,
        net: Arc<dyn Net>,
        data_dir: PathBuf,
        limits: Limits,
        hq_name: Arc<StdMutex<Option<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            net,
            data_dir,
            limits,
            hq_name,
            pumps: StdMutex::new(HashMap::new()),
            recv: StdMutex::new(HashMap::new()),
            confirmed: StdMutex::new(HashMap::new()),
            locks: StdMutex::new(HashMap::new()),
            verifying: StdMutex::new(HashSet::new()),
            resyncs_sent: Default::default(),
            rewinds_done: Default::default(),
        })
    }

    fn part_path(&self, x: &Xfer) -> PathBuf {
        self.data_dir.join("xfer-part").join(format!("{}-{}.part", component(&x.peer), component(&x.xfer_id)))
    }
    fn part_len(&self, x: &Xfer) -> u64 {
        std::fs::metadata(self.part_path(x)).map(|m| m.len()).unwrap_or(0)
    }
    fn lock_for(&self, x: &Xfer) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(key(x)).or_default().clone()
    }
    /// Whether a row's `peer` (which may be the `@hq` alias) is the hall `from`.
    fn peer_ok(&self, row_peer: &str, from: &str) -> bool {
        row_peer == from
            || (row_peer == super::engine::HQ_ALIAS && self.hq_name.lock().unwrap().as_deref() == Some(from))
    }
    async fn send(&self, to: &str, frame: Frame, payload: Vec<u8>) -> Result<(), HallError> {
        self.net.send(Wire::new(to, frame).with_payload(payload)).await
    }
    async fn say(&self, to: &str, frame: Frame) {
        let _ = self.send(to, frame, Vec::new()).await;
    }

    // ----------------------------------------------------------- checking

    pub fn validate(&self, metas: &[FileMeta]) -> Result<(), String> {
        if metas.len() > self.limits.max_files {
            return Err("Too many files".into());
        }
        let mut names = HashSet::new();
        for m in metas {
            if super::files::safe_name(&m.name).as_deref() != Some(m.name.as_str()) {
                return Err("A file name is not allowed".into());
            }
            if !names.insert(m.name.clone()) {
                return Err("Two files share a name".into());
            }
            if !valid_xfer_id(&m.xfer_id) || !valid_sha(&m.sha256) {
                return Err("A file is not described correctly".into());
            }
            if m.size > self.limits.max_file_bytes {
                return Err(format!("A file is larger than the limit of {} bytes", self.limits.max_file_bytes));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ sending

    /// Gives each source a transfer id.
    pub fn refs_for(&self, sources: Vec<Source>) -> Vec<FileRef> {
        sources.into_iter().map(|s| s.into_ref(new_id())).collect()
    }

    /// Records the files to send to `peer` (idempotent: a row that exists, or
    /// was cancelled, is left as it is).
    pub async fn ensure_send(&self, peer: &str, request_id: &str, kind: &str, refs: &[FileRef]) -> Result<(), HallError> {
        let t = now();
        for r in refs {
            xs::insert(
                &self.db,
                &Xfer {
                    xfer_id: r.xfer_id.clone(),
                    peer: peer.to_owned(),
                    direction: "send".into(),
                    request_id: request_id.to_owned(),
                    kind: kind.to_owned(),
                    name: r.name.clone(),
                    size: r.size as i64,
                    sha256: r.sha256.clone(),
                    path: r.path.clone(),
                    status: "pending".into(),
                    reason: String::new(),
                    retries: 0,
                    created_at: t.clone(),
                    updated_at: t.clone(),
                },
            )
            .await?;
        }
        xs::refresh_counts(&self.db, request_id).await
    }

    /// The receiver wants bytes from `offset`, up to `window` ahead.
    pub async fn on_want(self: &Arc<Self>, from: &str, xfer_id: &str, offset: u64, window: u64, resync: bool) {
        let rows = xs::find(&self.db, xfer_id, "send").await.unwrap_or_default();
        let Some(x) = rows.into_iter().find(|x| self.peer_ok(&x.peer, from)) else {
            self.say(from, Frame::XferCancel { xfer_id: xfer_id.to_owned(), reason: "这个文件没有记录".into() }).await;
            return;
        };
        if matches!(x.status.as_str(), "failed" | "cancelled") {
            self.say(from, Frame::XferCancel { xfer_id: xfer_id.to_owned(), reason: x.reason.clone() }).await;
            return;
        }
        if offset > x.size() {
            return;
        }
        // The receiver has the say: asking again for a file we call complete
        // means it lost it.
        if x.status == "complete" {
            let _ = xs::reopen(&self.db, &x).await;
            let _ = xs::refresh_counts(&self.db, &x.request_id).await;
        } else {
            let _ = xs::touch(&self.db, &x).await;
        }
        self.confirmed.lock().unwrap().insert(key(&x), offset);
        let window = window.clamp(1, self.limits.window.max(self.limits.chunk as u64));
        loop {
            let pump = {
                let mut pumps = self.pumps.lock().unwrap();
                match pumps.get(xfer_id) {
                    Some(p) => p.clone(),
                    None => {
                        let p = Arc::new(Pump {
                            st: StdMutex::new(PumpState { sent: offset, limit: offset, stopped: false, exited: false, rewound: Some((offset, Instant::now())) }),
                            wake: Notify::new(),
                        });
                        pumps.insert(xfer_id.to_owned(), p.clone());
                        let me = self.clone();
                        let (p2, x2) = (p.clone(), x.clone());
                        tokio::spawn(async move { me.run_pump(x2, p2).await });
                        p
                    }
                }
            };
            let mut st = pump.st.lock().unwrap();
            if st.exited || st.stopped {
                // It was ending as this arrived: make another.
                drop(st);
                let mut pumps = self.pumps.lock().unwrap();
                if pumps.get(xfer_id).is_some_and(|p| Arc::ptr_eq(p, &pump)) {
                    pumps.remove(xfer_id);
                }
                continue;
            }
            let twin = st.sent < x.size() && st.rewound.is_some_and(|(o, at)| o == offset && at.elapsed() < self.limits.stall * 3 / 4);
            if resync && !twin {
                st.sent = offset;
                st.limit = offset + window;
                st.rewound = Some((offset, Instant::now()));
                self.rewinds_done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                st.limit = st.limit.max(offset + window);
                st.sent = st.sent.max(offset);
            }
            drop(st);
            pump.wake.notify_one();
            return;
        }
    }

    async fn run_pump(self: Arc<Self>, x: Xfer, pump: Arc<Pump>) {
        let size = x.size();
        let mut file: Option<tokio::fs::File> = None;
        let mut at = u64::MAX;
        let ended = |me: &Arc<Self>, pump: &Arc<Pump>| {
            let mut pumps = me.pumps.lock().unwrap();
            if pumps.get(&x.xfer_id).is_some_and(|p| Arc::ptr_eq(p, pump)) {
                pumps.remove(&x.xfer_id);
            }
        };
        loop {
            let (sent, limit) = {
                let mut st = pump.st.lock().unwrap();
                if st.stopped {
                    st.exited = true;
                    break;
                }
                (st.sent, st.limit)
            };
            if sent >= limit || sent >= size {
                match tokio::time::timeout(Duration::from_secs(60), pump.wake.notified()).await {
                    Ok(()) => continue,
                    Err(_) => {
                        let mut st = pump.st.lock().unwrap();
                        if st.sent < st.limit && st.sent < size {
                            continue;
                        }
                        st.exited = true;
                        break;
                    }
                }
            }
            let n = (self.limits.chunk as u64).min(size - sent).min(limit - sent) as usize;
            let mut buf = vec![0u8; n];
            let read = async {
                if file.is_none() {
                    let f = tokio::fs::File::open(&x.path).await.map_err(|_| "文件打不开了".to_owned())?;
                    let len = f.metadata().await.map_err(|_| "文件打不开了".to_owned())?.len();
                    if len != size {
                        return Err("文件在发送时被改动了".to_owned());
                    }
                    file = Some(f);
                    at = u64::MAX;
                }
                let f = file.as_mut().unwrap();
                if at != sent {
                    f.seek(SeekFrom::Start(sent)).await.map_err(|_| "文件读不了".to_owned())?;
                }
                f.read_exact(&mut buf).await.map_err(|_| "文件读不了".to_owned())?;
                Ok::<(), String>(())
            }
            .await;
            if let Err(reason) = read {
                // The file is gone or changed: this transfer cannot finish.
                if xs::finish(&self.db, &x, "failed", &reason).await.unwrap_or(false) {
                    self.say(&x.peer, Frame::XferCancel { xfer_id: x.xfer_id.clone(), reason: reason.clone() }).await;
                    self.ended(&x, "failed", &reason, true).await;
                }
                pump.st.lock().unwrap().exited = true;
                break;
            }
            at = sent + n as u64;
            if self.send(&x.peer, Frame::XferChunk { xfer_id: x.xfer_id.clone(), offset: sent }, buf).await.is_err() {
                // The link is down; the receiver asks again when it is back.
                pump.st.lock().unwrap().exited = true;
                break;
            }
            let mut st = pump.st.lock().unwrap();
            if st.sent == sent {
                st.sent = sent + n as u64;
            } else {
                // Rewound while reading: the file position is stale.
                at = u64::MAX;
            }
        }
        ended(&self, &pump);
    }

    fn stop_pump(&self, xfer_id: &str) {
        if let Some(p) = self.pumps.lock().unwrap().remove(xfer_id) {
            p.st.lock().unwrap().stopped = true;
            p.wake.notify_one();
        }
    }

    /// The receiver's verdict on a file we sent.
    pub async fn on_done(&self, from: &str, xfer_id: &str, status: &str, reason: &str) {
        let rows = xs::find(&self.db, xfer_id, "send").await.unwrap_or_default();
        let Some(x) = rows.into_iter().find(|x| self.peer_ok(&x.peer, from)) else { return };
        match status {
            "complete" => {
                if xs::finish(&self.db, &x, "complete", "").await.unwrap_or(false) {
                    self.ended(&x, "complete", "", false).await;
                }
                self.stop_pump(xfer_id);
            }
            "failed" => {
                if xs::finish(&self.db, &x, "failed", reason).await.unwrap_or(false) {
                    self.ended(&x, "failed", reason, false).await;
                }
                self.stop_pump(xfer_id);
            }
            "unknown" if x.kind == "attachment" => {
                // An attachment whose dispatch was accepted is known there; if
                // not, the files are gone with the request.
                if let Ok(Some(row)) = store::get_outbox(&self.db, &x.request_id).await {
                    if row.status != "sending" && xs::finish(&self.db, &x, "failed", "对方没有这个文件的记录").await.unwrap_or(false) {
                        self.ended(&x, "failed", "对方没有这个文件的记录", false).await;
                        self.stop_pump(xfer_id);
                    }
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------- receiving

    /// Opens the transfers for files `peer` announced for `request_id`.
    /// Idempotent: the flag says whether any transfer is new. A file of no
    /// bytes is complete at once.
    pub async fn accept(&self, peer: &str, request_id: &str, kind: &str, metas: &[FileMeta]) -> Result<(Vec<FileRef>, bool), HallError> {
        self.validate(metas).map_err(HallError::invalid_input)?;
        let dir = dir_for(&self.data_dir, if kind == "attachment" { "in" } else { "out" }, peer, request_id);
        let t = now();
        let mut refs = Vec::new();
        let mut any_new = false;
        for m in metas {
            let path = dir.join(&m.name);
            let fresh = xs::insert(
                &self.db,
                &Xfer {
                    xfer_id: m.xfer_id.clone(),
                    peer: peer.to_owned(),
                    direction: "recv".into(),
                    request_id: request_id.to_owned(),
                    kind: kind.to_owned(),
                    name: m.name.clone(),
                    size: m.size as i64,
                    sha256: m.sha256.clone(),
                    path: path.to_string_lossy().into_owned(),
                    status: "pending".into(),
                    reason: String::new(),
                    retries: 0,
                    created_at: t.clone(),
                    updated_at: t.clone(),
                },
            )
            .await?;
            any_new |= fresh;
            if fresh && m.size == 0 {
                const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
                let x = xs::get(&self.db, &m.xfer_id, "recv", peer).await?.ok_or_else(|| store::storage("xfer"))?;
                if m.sha256 == EMPTY && std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&path, b"").is_ok() {
                    xs::finish(&self.db, &x, "complete", "").await?;
                } else {
                    xs::finish(&self.db, &x, "failed", "sha256 与大小不符").await?;
                }
            }
            refs.push(FileRef {
                name: m.name.clone(),
                path: path.to_string_lossy().into_owned(),
                size: m.size,
                sha256: m.sha256.clone(),
                xfer_id: m.xfer_id.clone(),
            });
        }
        xs::refresh_counts(&self.db, request_id).await?;
        Ok((refs, any_new))
    }

    /// Same-hall files: copied, not sent. Each becomes a finished receive row
    /// so it can be listed and downloaded like any other.
    pub async fn store_local(&self, me: &str, request_id: &str, kind: &str, refs: &[FileRef]) -> Result<Vec<FileRef>, HallError> {
        let dir = dir_for(&self.data_dir, if kind == "attachment" { "in" } else { "out" }, me, request_id);
        let (refs2, dir2) = (refs.to_vec(), dir.clone());
        let copied = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir2)?;
            for r in &refs2 {
                let to = dir2.join(&r.name);
                if std::fs::canonicalize(&r.path).ok() != std::fs::canonicalize(&to).ok() {
                    std::fs::copy(&r.path, &to)?;
                }
            }
            Ok(())
        })
        .await;
        if !matches!(copied, Ok(Ok(()))) {
            return Err(HallError::io_error("A file could not be copied"));
        }
        let t = now();
        let mut out = Vec::new();
        for r in refs {
            let path = dir.join(&r.name).to_string_lossy().into_owned();
            let x = Xfer {
                xfer_id: r.xfer_id.clone(),
                peer: me.to_owned(),
                direction: "recv".into(),
                request_id: request_id.to_owned(),
                kind: kind.to_owned(),
                name: r.name.clone(),
                size: r.size as i64,
                sha256: r.sha256.clone(),
                path: path.clone(),
                status: "complete".into(),
                reason: String::new(),
                retries: 0,
                created_at: t.clone(),
                updated_at: t.clone(),
            };
            xs::insert(&self.db, &x).await?;
            out.push(FileRef { path, ..r.clone() });
        }
        xs::refresh_counts(&self.db, request_id).await?;
        Ok(out)
    }

    /// Asks for the bytes of every open transfer of one request.
    pub async fn want_request(self: &Arc<Self>, request_id: &str) {
        for x in xs::for_request(&self.db, request_id).await.unwrap_or_default() {
            if x.recv() && x.is_open() {
                self.send_want(&x, true).await;
            }
        }
    }

    /// A link came up: ask again for everything still open.
    pub async fn link_up(self: &Arc<Self>) {
        for x in xs::open(&self.db, "recv").await.unwrap_or_default() {
            self.send_want(&x, true).await;
        }
    }

    async fn send_want(self: &Arc<Self>, x: &Xfer, resync: bool) {
        self.send_want_at(x, resync, true).await
    }

    /// `timers`: whether this restarts the wait for progress. An answer to a
    /// sender's question must not, or a sender that keeps asking would keep a
    /// receiver from ever noticing that nothing arrives.
    async fn send_want_at(self: &Arc<Self>, x: &Xfer, resync: bool, timers: bool) {
        let have = self.part_len(x).min(x.size());
        if have == x.size() && x.size() > 0 {
            // Everything is here (the last verify never ran): check it now.
            self.clone().start_verify(x.clone());
            return;
        }
        if resync {
            self.resyncs_sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let window = {
            let mut st = self.recv.lock().unwrap();
            let e = st.entry(key(x)).or_insert_with(|| RecvState::new(0, Instant::now(), self.limits.first_window()));
            if timers {
                e.last_want = Instant::now();
                e.last_progress = Instant::now();
            }
            e.granted = have;
            e.win
        };
        self.say(&x.peer, Frame::XferWant { xfer_id: x.xfer_id.clone(), offset: have, window, resync }).await;
    }

    pub async fn on_chunk(self: &Arc<Self>, from: &str, xfer_id: &str, offset: u64, payload: Vec<u8>) {
        let Ok(Some(x)) = xs::get(&self.db, xfer_id, "recv", from).await else {
            self.say(from, Frame::XferCancel { xfer_id: xfer_id.to_owned(), reason: "这个文件没有记录".into() }).await;
            return;
        };
        match x.status.as_str() {
            "pending" | "active" => {}
            "complete" => {
                self.say(from, Frame::XferDone { xfer_id: xfer_id.to_owned(), status: "complete".into(), reason: String::new() }).await;
                return;
            }
            _ => {
                self.say(from, Frame::XferCancel { xfer_id: xfer_id.to_owned(), reason: x.reason.clone() }).await;
                return;
            }
        }
        let lock = self.lock_for(&x);
        let _guard = lock.lock().await;
        let part = self.part_path(&x);
        let cur = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if offset > cur {
            // A gap: something was lost. Ask again, but not once per chunk.
            let again = {
                let st = self.recv.lock().unwrap();
                st.get(&key(&x)).is_none_or(|s| s.last_want.elapsed() > Duration::from_secs(1))
            };
            if again {
                self.send_want(&x, true).await;
            }
            return;
        }
        let skip = (cur - offset) as usize;
        if skip >= payload.len() {
            return;
        }
        let data = &payload[skip..];
        let new_len = cur + data.len() as u64;
        if new_len > x.size() {
            drop(_guard);
            self.fail(&x, "收到的数据比声明的大").await;
            return;
        }
        let wrote = async {
            if let Some(dir) = part.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let mut f = tokio::fs::OpenOptions::new().create(true).append(true).open(&part).await?;
            f.write_all(data).await?;
            f.flush().await
        }
        .await;
        if wrote.is_err() {
            drop(_guard);
            self.fail(&x, "写不进磁盘").await;
            return;
        }
        let (touch, credit) = {
            let mut st = self.recv.lock().unwrap();
            let known = st.contains_key(&key(&x));
            let e = st
                .entry(key(&x))
                .or_insert_with(|| RecvState::new(cur, Instant::now() - Duration::from_secs(60), self.limits.first_window()));
            if known {
                // What the link carries: this chunk over the time since the
                // last progress (or the request). A slower sample counts at
                // once, a faster one only a little, so a burst after a gap
                // does not make the receiver impatient.
                let sample = data.len() as f64 / e.last_progress.elapsed().as_secs_f64().max(0.001);
                e.rate = if e.rate == 0.0 || sample < e.rate { sample } else { e.rate * 0.8 + sample * 0.2 };
            }
            e.last_progress = Instant::now();
            let touch = x.status == "pending" || e.last_touch.elapsed() > Duration::from_secs(5);
            if touch {
                e.last_touch = Instant::now();
            }
            // Give the sender more room once half of the window has been used.
            let credit = new_len < x.size() && new_len.saturating_sub(e.granted) >= e.win / 2;
            if credit {
                e.granted = new_len;
                e.win = (e.win * 2).min(self.limits.window);
            }
            (touch, credit.then_some(e.win))
        };
        if touch {
            let _ = xs::touch(&self.db, &x).await;
        }
        if new_len == x.size() {
            drop(_guard);
            self.clone().start_verify(x);
        } else if let Some(window) = credit {
            self.say(from, Frame::XferWant { xfer_id: xfer_id.to_owned(), offset: new_len, window, resync: false }).await;
        }
    }

    fn start_verify(self: Arc<Self>, x: Xfer) {
        if !self.verifying.lock().unwrap().insert(key(&x)) {
            return;
        }
        tokio::spawn(async move {
            self.verify(&x).await;
            self.verifying.lock().unwrap().remove(&key(&x));
        });
    }

    async fn verify(self: &Arc<Self>, x: &Xfer) {
        let part = self.part_path(x);
        let p2 = part.clone();
        let hashed = tokio::task::spawn_blocking(move || hash_file(&p2)).await;
        let lock = self.lock_for(x);
        let _guard = lock.lock().await;
        let Ok(Some(cur)) = xs::get(&self.db, &x.xfer_id, "recv", &x.peer).await else { return };
        if !cur.is_open() {
            return;
        }
        let good = matches!(&hashed, Ok(Ok((len, sha))) if *len == x.size() && *sha == x.sha256);
        if good {
            let to = PathBuf::from(&x.path);
            let moved = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                if let Some(dir) = to.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let _ = std::fs::remove_file(&to);
                if std::fs::rename(&part, &to).is_err() {
                    std::fs::copy(&part, &to)?;
                    std::fs::remove_file(&part)?;
                }
                Ok(())
            })
            .await;
            if !matches!(moved, Ok(Ok(()))) {
                drop(_guard);
                self.fail(x, "文件放不到位").await;
                return;
            }
            if xs::finish(&self.db, x, "complete", "").await.unwrap_or(false) {
                self.recv.lock().unwrap().remove(&key(x));
                self.say(&x.peer, Frame::XferDone { xfer_id: x.xfer_id.clone(), status: "complete".into(), reason: String::new() }).await;
                self.ended(x, "complete", "", true).await;
            }
            return;
        }
        let _ = std::fs::remove_file(&part);
        if cur.retries == 0 {
            // Once more from zero before giving up.
            let _ = xs::set_retries(&self.db, &cur, 1, "sha256 不一致，从头重传").await;
            tracing::warn!("sha256 of {} did not match; fetching it again", x.name);
            drop(_guard);
            self.send_want(&cur, true).await;
        } else {
            drop(_guard);
            self.fail(x, "sha256 不一致（已从头重传一次）").await;
        }
    }

    /// Ends a receive as failed, tells the sender, removes the partial file.
    async fn fail(&self, x: &Xfer, reason: &str) {
        let _ = std::fs::remove_file(self.part_path(x));
        if xs::finish(&self.db, x, "failed", reason).await.unwrap_or(false) {
            self.recv.lock().unwrap().remove(&key(x));
            self.say(&x.peer, Frame::XferDone { xfer_id: x.xfer_id.clone(), status: "failed".into(), reason: reason.to_owned() }).await;
            self.ended(x, "failed", reason, true).await;
        }
    }

    // ------------------------------------------------------------- others

    /// The peer stopped this transfer.
    pub async fn on_cancel(&self, from: &str, xfer_id: &str, reason: &str) {
        let mut rows = xs::find(&self.db, xfer_id, "recv").await.unwrap_or_default();
        rows.retain(|x| x.peer == from);
        rows.extend(xs::find(&self.db, xfer_id, "send").await.unwrap_or_default().into_iter().filter(|x| self.peer_ok(&x.peer, from)));
        for x in rows {
            let _ = std::fs::remove_file(self.part_path(&x));
            self.stop_pump(&x.xfer_id);
            let why = if reason.is_empty() { "对方取消了传输".to_owned() } else { reason.to_owned() };
            if xs::finish(&self.db, &x, "cancelled", &why).await.unwrap_or(false) {
                self.recv.lock().unwrap().remove(&key(&x));
                self.ended(&x, "cancelled", &why, true).await;
            }
        }
    }

    /// The sender asks how a file is doing: answer with what we know.
    pub async fn on_query(self: &Arc<Self>, from: &str, xfer_id: &str) {
        match xs::get(&self.db, xfer_id, "recv", from).await {
            Ok(Some(x)) => match x.status.as_str() {
                "complete" => self.say(from, Frame::XferDone { xfer_id: xfer_id.to_owned(), status: "complete".into(), reason: String::new() }).await,
                "failed" => self.say(from, Frame::XferDone { xfer_id: xfer_id.to_owned(), status: "failed".into(), reason: x.reason.clone() }).await,
                "cancelled" => self.say(from, Frame::XferCancel { xfer_id: xfer_id.to_owned(), reason: x.reason.clone() }).await,
                _ => {
                    // Rewind the sender only if nothing is arriving; on a slow
                    // link the question comes while the data is on its way.
                    let quiet = {
                        let st = self.recv.lock().unwrap();
                        st.get(&key(&x)).is_none_or(|s| s.last_progress.elapsed() > self.stall_for(s))
                    };
                    self.send_want_at(&x, quiet, quiet).await
                }
            },
            Ok(None) => self.say(from, Frame::XferDone { xfer_id: xfer_id.to_owned(), status: "unknown".into(), reason: String::new() }).await,
            Err(_) => {}
        }
    }

    /// Cancels every open transfer of a request, here and at the other end.
    /// `peer`: only the ones with that hall (a receiver's item is keyed by it).
    pub async fn cancel_request(&self, request_id: &str, peer: Option<&str>, reason: &str) {
        for x in xs::for_request(&self.db, request_id).await.unwrap_or_default() {
            if !x.is_open() || peer.is_some_and(|p| !self.peer_ok(&x.peer, p) && !self.peer_ok(p, &x.peer)) {
                continue;
            }
            let _ = std::fs::remove_file(self.part_path(&x));
            self.stop_pump(&x.xfer_id);
            if xs::finish(&self.db, &x, "cancelled", reason).await.unwrap_or(false) {
                self.recv.lock().unwrap().remove(&key(&x));
                self.say(&x.peer, Frame::XferCancel { xfer_id: x.xfer_id.clone(), reason: reason.to_owned() }).await;
                self.ended(&x, "cancelled", reason, false).await;
            }
        }
        let _ = xs::refresh_counts(&self.db, request_id).await;
    }

    /// What a transfer's end means for the request it belongs to.
    async fn ended(&self, x: &Xfer, status: &str, reason: &str, propagate: bool) {
        if status == "complete" {
            let _ = xs::refresh_counts(&self.db, &x.request_id).await;
            return;
        }
        // A failed file must fail its item before the counter lets it start.
        self.ended_failed(x, status, reason, propagate).await;
        let _ = xs::refresh_counts(&self.db, &x.request_id).await;
    }

    async fn ended_failed(&self, x: &Xfer, status: &str, reason: &str, propagate: bool) {
        let _ = store::audit(
            &self.db,
            Audit {
                direction: if x.recv() { "in" } else { "out" },
                event: "file_transfer".into(),
                origin_hall: if x.recv() { x.peer.clone() } else { String::new() },
                target_hall: if x.recv() { String::new() } else { x.peer.clone() },
                request_id: x.request_id.clone(),
                decision: status.into(),
                reason: format!("{}：{reason}", x.name),
                ..Audit::default()
            },
        )
        .await;
        if !propagate {
            return;
        }
        match (x.direction.as_str(), x.kind.as_str()) {
            ("recv", "attachment") => {
                if let Ok(Some(item)) = store::item_by_request(&self.db, &x.peer, &x.request_id).await {
                    // The sender's own stop arrives as a cancel just ahead of the
                    // stop itself: the item ends the way a stop ends it.
                    let (state, text) = if status == "cancelled" && reason == SENDER_STOPPED {
                        ("stopped_by_sender", crate::tasks::runtime::RESULT_STOPPED_BY_SENDER.to_owned())
                    } else {
                        ("failed", format!("附件 {} 没有传完：{reason}", x.name))
                    };
                    if store::finish_item(&self.db, &item.item_id, &["queued", "paused"], state, &text, "[]").await.unwrap_or(false) {
                        self.cancel_siblings(x).await;
                    }
                }
            }
            ("recv", "result") => {
                let _ = store::set_outbox_note(&self.db, &x.request_id, &format!("结果文件 {} 没有收到：{reason}", x.name)).await;
            }
            _ => {}
        }
    }

    async fn cancel_siblings(&self, x: &Xfer) {
        for s in xs::for_request(&self.db, &x.request_id).await.unwrap_or_default() {
            if s.is_open() && s.peer == x.peer && s.recv() {
                let _ = std::fs::remove_file(self.part_path(&s));
                if xs::finish(&self.db, &s, "cancelled", "同一请求的另一个文件失败了").await.unwrap_or(false) {
                    self.say(&s.peer, Frame::XferCancel { xfer_id: s.xfer_id.clone(), reason: "同一请求的另一个文件失败了".into() }).await;
                }
            }
        }
        let _ = xs::refresh_counts(&self.db, &x.request_id).await;
    }

    // ------------------------------------------------------------ upkeep

    /// How long to wait for something to arrive: the configured stall, or
    /// four times what the biggest chunk takes at the measured rate.
    fn stall_for(&self, s: &RecvState) -> Duration {
        if s.rate <= 0.0 {
            return self.limits.stall;
        }
        let one = self.limits.chunk.min(self.limits.window as usize) as f64 / s.rate;
        let slow = Duration::from_secs_f64((4.0 * one).min(STALL_CAP.as_secs_f64()));
        self.limits.stall.max(slow)
    }

    /// Called by the engine's tick (`n` counts ticks of half a second).
    pub async fn tick(self: &Arc<Self>, n: u64) {
        // Receivers: ask again where nothing has moved for a while. A transfer
        // this process knows nothing about yet (after a restart) counts as
        // quiet once its row is older than that.
        let old = (Utc::now() - ChronoDuration::milliseconds(self.limits.stall.as_millis() as i64)).to_rfc3339_opts(SecondsFormat::Millis, true);
        for x in xs::open(&self.db, "recv").await.unwrap_or_default() {
            let quiet = {
                let st = self.recv.lock().unwrap();
                match st.get(&key(&x)) {
                    None => x.updated_at < old,
                    Some(s) => {
                        let wait = self.stall_for(s);
                        s.last_progress.elapsed() > wait && s.last_want.elapsed() > wait
                    }
                }
            };
            if quiet {
                self.send_want(&x, true).await;
            }
        }
        // Senders: ask how a file we have not heard about is doing.
        if n.is_multiple_of(10) {
            let before = (Utc::now() - ChronoDuration::seconds(self.limits.stall.as_secs() as i64 + 5)).to_rfc3339_opts(SecondsFormat::Millis, true);
            for x in xs::stale(&self.db, &before).await.unwrap_or_default() {
                if !x.recv() {
                    self.say(&x.peer, Frame::XferQuery { xfer_id: x.xfer_id.clone() }).await;
                }
            }
        }
        if n.is_multiple_of(120) {
            self.gc().await;
        }
    }

    /// Drops what nobody has touched for `partial_ttl`.
    pub async fn gc(&self) {
        let before = (Utc::now() - ChronoDuration::seconds(self.limits.partial_ttl.as_secs() as i64)).to_rfc3339_opts(SecondsFormat::Millis, true);
        for x in xs::stale(&self.db, &before).await.unwrap_or_default() {
            let _ = std::fs::remove_file(self.part_path(&x));
            self.stop_pump(&x.xfer_id);
            let why = "很久没有进展，已清理";
            if xs::finish(&self.db, &x, "failed", why).await.unwrap_or(false) {
                self.recv.lock().unwrap().remove(&key(&x));
                self.say(&x.peer, Frame::XferCancel { xfer_id: x.xfer_id.clone(), reason: why.into() }).await;
                self.ended(&x, "failed", why, true).await;
            }
        }
    }

    // ------------------------------------------------------------ screens

    pub async fn view(&self, limit: i64) -> Result<Vec<XferView>, HallError> {
        let rows = xs::list(&self.db, limit).await?;
        let confirmed = self.confirmed.lock().unwrap().clone();
        Ok(rows
            .into_iter()
            .map(|x| {
                let offset = if x.status == "complete" {
                    x.size()
                } else if x.recv() {
                    self.part_len(&x).min(x.size())
                } else {
                    confirmed.get(&key(&x)).copied().unwrap_or(0).min(x.size())
                };
                XferView { xfer: x, offset }
            })
            .collect())
    }

    /// A finished receive by id, for a download.
    pub async fn finished(&self, xfer_id: &str) -> Result<Option<Xfer>, HallError> {
        Ok(xs::find(&self.db, xfer_id, "recv").await?.into_iter().find(|x| x.status == "complete"))
    }

    /// A file this hall holds for a download: one it received (finished) or
    /// one it sent (still on disk).
    pub async fn readable(&self, xfer_id: &str) -> Result<Option<Xfer>, HallError> {
        if let Some(x) = self.finished(xfer_id).await? {
            return Ok(Some(x));
        }
        Ok(xs::find(&self.db, xfer_id, "send").await?.into_iter().find(|x| x.status != "failed" && std::path::Path::new(&x.path).is_file()))
    }

    /// How often this process asked a sender to start over (receiver side)
    /// and how often it actually rewound its own sending (sender side).
    pub fn stats(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.resyncs_sent.load(Relaxed), self.rewinds_done.load(Relaxed))
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }
}
