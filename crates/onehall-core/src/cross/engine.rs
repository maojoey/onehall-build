//! The hall's cross-hall engine: receives frames, applies the rules, starts
//! queued work one item per target, follows runs to their end, and keeps the
//! sender's outbox in step. One `tick` does everything that waits on time.
use super::files::{describe, resolve_in};
use super::uploads::Uploads;
use super::xfer::{Limits, Xfers};
use super::model::*;
use super::runner::{End, RunState, Runner};
use super::store::{self, Audit, Intake, Item, Outbox};
use super::wire::{Ack, Frame, Wire};
use super::MAX_HOPS;
use crate::{error::HallError, tasks::runtime::RESULT_STOPPED_BY_SENDER};
use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};
use tokio::sync::{oneshot, Mutex};

/// How frames leave this hall. The server's WebSocket link implements it.
#[async_trait]
pub trait Net: Send + Sync {
    /// Queue a frame for the hall named in `wire.to`; `Err` when it cannot go
    /// now (the engine retries what must not be lost).
    async fn send(&self, wire: Wire) -> Result<(), HallError>;
    /// Names of the halls that can be reached right now.
    fn online(&self) -> Vec<String>;
}

pub const HQ_ALIAS: &str = "@hq";

/// The result a stopped item carries when its own hall ended it.
pub const RESULT_CANCELLED_HERE: &str = "已被本堂取消";

pub struct Outgoing {
    pub origin_member: String,
    /// Where relative file paths are read from (and the limit of them).
    pub origin_session: Option<String>,
    pub origin_cwd: Option<PathBuf>,
    pub target_hall: String,
    pub target_member: String,
    pub mode: Mode,
    pub title: String,
    pub body: String,
    pub files: Vec<String>,
    /// The queue item this work is done for (a forward or a split).
    pub parent_item: Option<String>,
    /// Supplying one makes the send idempotent.
    pub request_id: Option<String>,
    /// Finished browser uploads to send along (see `uploads`).
    pub uploads: Vec<String>,
}

pub struct Engine {
    pub(super) db: DatabaseConnection,
    pub(super) runner: Arc<dyn Runner>,
    pub(super) net: Arc<dyn Net>,
    pub(super) data_dir: PathBuf,
    intake: Mutex<()>,
    queries: StdMutex<HashMap<String, oneshot::Sender<Value>>>,
    hq_name: Arc<StdMutex<Option<String>>>,
    pub(super) xfers: Arc<Xfers>,
    uploads: Arc<Uploads>,
    ticks: AtomicU64,
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Engine {
    pub fn new(
        db: DatabaseConnection,
        runner: Arc<dyn Runner>,
        net: Arc<dyn Net>,
        data_dir: PathBuf,
    ) -> Arc<Self> {
        Self::with_limits(db, runner, net, data_dir, Limits::from_env())
    }
    pub fn with_limits(
        db: DatabaseConnection,
        runner: Arc<dyn Runner>,
        net: Arc<dyn Net>,
        data_dir: PathBuf,
        limits: Limits,
    ) -> Arc<Self> {
        let hq_name = Arc::new(StdMutex::new(None));
        Arc::new(Self {
            xfers: Xfers::new(db.clone(), net.clone(), data_dir.clone(), limits.clone(), hq_name.clone()),
            uploads: Arc::new(Uploads::new(db.clone(), &data_dir, limits)),
            db,
            runner,
            net,
            data_dir,
            intake: Mutex::new(()),
            queries: StdMutex::new(HashMap::new()),
            hq_name,
            ticks: AtomicU64::new(0),
        })
    }
    pub fn xfers(&self) -> &Arc<Xfers> {
        &self.xfers
    }
    pub fn uploads(&self) -> &Arc<Uploads> {
        &self.uploads
    }
    /// A task for one of this hall's members, started now, with finished
    /// browser uploads attached. Attachments are copied under the data folder
    /// and listed in the prompt; the run is not held to a narrower tier (the
    /// owner made it).
    pub async fn create_task(&self, member_id: &str, title: &str, body: &str, uploads: &[String]) -> Result<String, HallError> {
        if member_id.trim().is_empty() {
            return Err(invalid("Choose a member"));
        }
        if title.trim().is_empty() {
            return Err(invalid("The task needs a title"));
        }
        if uploads.len() > self.xfers.limits().max_files {
            return Err(invalid("Too many files"));
        }
        let dir = self.data_dir.join("task-files").join(uuid::Uuid::new_v4().simple().to_string());
        let mut paths = Vec::new();
        for id in uploads {
            let src = self.uploads.resolve(id).await?;
            let to = dir.join(&src.name);
            let (from, to2, d2) = (src.path.clone(), to.clone(), dir.clone());
            tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                std::fs::create_dir_all(&d2)?;
                // A link costs nothing for a big file; a copy where it cannot.
                if std::fs::hard_link(&from, &to2).is_err() {
                    std::fs::copy(&from, &to2)?;
                }
                Ok(())
            })
            .await
            .map_err(|_| HallError::io_error("Could not keep an attachment"))?
            .map_err(HallError::io)?;
            paths.push(to);
        }
        let mut prompt = body.trim().to_owned();
        if !paths.is_empty() {
            prompt.push_str("\n\n附件（已保存在本机）：\n");
            for p in &paths {
                prompt.push_str(&format!("- {}\n", p.display()));
            }
        }
        self.runner.start(member_id, title.trim(), &prompt, "all").await
    }

    /// A link to a hall came up (or this hall started): ask again for every
    /// file that is still on its way.
    pub async fn link_up(&self) {
        self.xfers.link_up().await;
    }
    pub fn database(&self) -> &DatabaseConnection {
        &self.db
    }
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(super) async fn me(&self) -> Result<store::Identity, HallError> {
        store::identity(&self.db)
            .await?
            .ok_or_else(|| HallError::configuration_missing("Set this hall's name first"))
    }

    // ------------------------------------------------------------- sending

    /// Records and sends one dispatch. Returns the outbox row; a refusal at the
    /// sender (hop limit) is a row with status `denied`, not an error.
    pub async fn dispatch(&self, o: Outgoing) -> Result<Outbox, HallError> {
        let me = self.me().await?;
        if let Some(id) = &o.request_id {
            if let Some(existing) = store::get_outbox(&self.db, id).await? {
                if existing.origin_member != o.origin_member {
                    return Err(invalid("Request id already in use"));
                }
                return Ok(existing);
            }
        }
        let request_id = o.request_id.clone().unwrap_or_else(uuid);
        let target = o.target_hall.trim().to_owned();
        let local = target.is_empty() || target == me.name;
        let parent = match &o.parent_item {
            Some(id) => Some(store::get_item(&self.db, id).await?),
            None => None,
        };
        let hops = match (&parent, local) {
            (Some(p), true) => p.hops,
            (Some(p), false) => p.hops + 1,
            (None, true) => 0,
            (None, false) => 1,
        };
        let file_refs = if o.files.is_empty() && o.uploads.is_empty() {
            vec![]
        } else {
            let mut sources = Vec::new();
            if !o.files.is_empty() {
                let root = o.origin_cwd.as_deref().ok_or_else(|| invalid("Files need a sending member"))?;
                let found = resolve_in(&[root.to_path_buf(), self.data_dir.join("cross-files")], &o.files)?;
                sources.extend(describe(found, &self.xfers.limits).await?);
            }
            for id in &o.uploads {
                sources.push(self.uploads.resolve(id).await?);
            }
            let mut names = std::collections::BTreeSet::new();
            if sources.len() > self.xfers.limits.max_files || sources.iter().any(|s| !names.insert(s.name.clone())) {
                return Err(invalid("Too many files, or two files share a name"));
            }
            self.xfers.refs_for(sources)
        };
        let blobs: Vec<FileMeta> = file_refs.iter().map(FileRef::meta).collect();
        let env = Envelope {
            request_id: request_id.clone(),
            origin_hall: me.name.clone(),
            origin_hall_id: me.hall_id.clone(),
            origin_member: o.origin_member.clone(),
            target_hall: if local { String::new() } else { target.clone() },
            target_member: o.target_member.trim().to_owned(),
            hops,
            mode: o.mode,
            title: o.title.clone(),
            body: o.body.clone(),
            files: blobs,
        };
        envelope_valid(&env)?;
        let t = store::now();
        let mut row = Outbox {
            origin_session: o.origin_session.clone(),
            request_id: request_id.clone(),
            origin_member: o.origin_member.clone(),
            target_hall: if local { me.name.clone() } else { target.clone() },
            target_member: (!env.target_member.is_empty()).then(|| env.target_member.clone()),
            mode: o.mode.as_str().into(),
            title: env.title.trim().into(),
            body: env.body.clone(),
            files: serde_json::to_string(&file_refs).unwrap_or_else(|_| "[]".into()),
            hops,
            parent_item: o.parent_item.clone(),
            status: "sending".into(),
            reason: String::new(),
            result: String::new(),
            result_files: "[]".into(),
            cancel_requested: false,
            files_pending: 0,
            result_pending: 0,
            created_at: t.clone(),
            updated_at: t,
        };
        let audit = |decision: &str, reason: &str| Audit {
            direction: "out",
            event: "dispatch".into(),
            origin_hall: me.name.clone(),
            origin_member: o.origin_member.clone(),
            target_hall: row.target_hall.clone(),
            target_member: env.target_member.clone(),
            request_id: request_id.clone(),
            hops,
            decision: decision.into(),
            reason: reason.into(),
        };
        if !local && hops > MAX_HOPS {
            row.status = "denied".into();
            row.reason = format!("This request was already forwarded {MAX_HOPS} times");
            store::insert_outbox(&self.db, &row).await?;
            store::audit(&self.db, audit("denied_hop_limit", &row.reason)).await?;
            return Ok(row);
        }
        store::insert_outbox(&self.db, &row).await?;
        if local {
            let ack = self.receive_with(true, env, &file_refs).await?;
            self.apply_ack(&request_id, ack).await?;
        } else {
            // The files are on record before the dispatch leaves: the receiver
            // asks for them as soon as it has accepted it.
            self.xfers.ensure_send(&row.target_hall, &request_id, "attachment", &file_refs).await?;
            store::audit(&self.db, audit("sent", "")).await?;
            // A closed link is fine: the tick sends it when the link is back.
            let _ = self.send_dispatch(&row).await;
        }
        store::get_outbox(&self.db, &request_id)
            .await?
            .ok_or_else(|| store::storage("outbox"))
    }

    async fn send_dispatch(&self, row: &Outbox) -> Result<(), HallError> {
        let me = self.me().await?;
        let files: Vec<FileMeta> = serde_json::from_str::<Vec<FileRef>>(&row.files).unwrap_or_default().iter().map(FileRef::meta).collect();
        self.net
            .send(Wire::new(
                row.target_hall.clone(),
                Frame::Dispatch {
                    env: Envelope {
                        request_id: row.request_id.clone(),
                        origin_hall: me.name,
                        origin_hall_id: me.hall_id,
                        origin_member: row.origin_member.clone(),
                        target_hall: row.target_hall.clone(),
                        target_member: row.target_member.clone().unwrap_or_default(),
                        hops: row.hops,
                        mode: if row.mode == "steer" { Mode::Steer } else { Mode::Queue },
                        title: row.title.clone(),
                        body: row.body.clone(),
                        files,
                    },
                },
            ))
            .await
    }

    async fn apply_ack(&self, request_id: &str, ack: Ack) -> Result<(), HallError> {
        match ack {
            Ack::Accepted { status } | Ack::Duplicate { status } => {
                store::update_outbox(&self.db, request_id, &status, "", None, None).await
            }
            Ack::Denied { code, reason } => {
                self.xfers.cancel_request(request_id, None, &reason).await;
                store::update_outbox(&self.db, request_id, "denied", &format!("{code}: {reason}"), None, None).await
            }
        }
    }

    // ----------------------------------------------------------- receiving

    /// The receiver's side of a dispatch (also used for same-hall work).
    pub async fn receive(&self, local: bool, env: Envelope) -> Result<Ack, HallError> {
        self.receive_with(local, env, &[]).await
    }

    /// As [`receive`](Self::receive); for same-hall work `local_files` are the
    /// files to copy in (they are not sent).
    pub(super) async fn receive_with(&self, local: bool, env: Envelope, local_files: &[FileRef]) -> Result<Ack, HallError> {
        let _serial = self.intake.lock().await;
        Ok(match store::intake(&self.db, local, &env).await? {
            Intake::Duplicate(i) => Ack::Duplicate { status: i.status },
            Intake::Denied { code, reason } => Ack::Denied { code: code.into(), reason },
            Intake::Accepted(item) => {
                if !env.files.is_empty() {
                    // The item waits (`files_pending`) until every file is here.
                    let saved = if local {
                        if local_files.len() == env.files.len() {
                            self.xfers.store_local(&env.origin_hall, &env.request_id, "attachment", local_files).await
                        } else {
                            Err(invalid("The files are missing"))
                        }
                    } else {
                        self.xfers.accept(&env.origin_hall, &env.request_id, "attachment", &env.files).await.map(|(refs, _)| refs)
                    };
                    match saved {
                        Ok(refs) => {
                            let json = serde_json::to_string(&refs).unwrap_or_else(|_| "[]".into());
                            store::set_item_files(&self.db, &item.item_id, &json).await?;
                        }
                        Err(e) => {
                            store::finish_item(&self.db, &item.item_id, &["queued"], "failed", &e.message, "[]").await?;
                            self.xfers.cancel_request(&env.request_id, Some(&env.origin_hall), &e.message).await;
                            return Ok(Ack::Denied { code: "bad_files".into(), reason: e.message });
                        }
                    }
                }
                Ack::Accepted { status: "queued".into() }
            }
        })
    }

    /// One frame from the link. `wire.from` is the authenticated sender.
    pub async fn on_wire(&self, wire: Wire) {
        if let Err(e) = self.handle(wire).await {
            tracing::warn!("cross frame failed: {}", e.message);
        }
    }

    fn frame_to(&self, to: &str, frame: Frame) -> Wire {
        Wire::new(to, frame)
    }

    async fn sender_ok(&self, row: &Outbox, from: &str) -> bool {
        if row.target_hall == from {
            return true;
        }
        row.target_hall == HQ_ALIAS
            && self.hq_name.lock().unwrap().as_deref().is_some_and(|n| n == from)
    }

    async fn handle(&self, w: Wire) -> Result<(), HallError> {
        let from = w.from.clone();
        // The relay stamped who this is; remember it (and carry a rename over).
        store::learn_hall(&self.db, &w.from_id, &w.from).await?;
        match w.frame {
            Frame::Hello { name, .. } => {
                *self.hq_name.lock().unwrap() = Some(name);
            }
            Frame::Dispatch { mut env } => {
                // Whatever the sender wrote, the relay's stamp is the origin.
                env.origin_hall = from.clone();
                env.origin_hall_id = w.from_id.clone();
                let ack = self.receive(false, env.clone()).await?;
                // Only a dispatch seen for the first time starts the transfers: a
                // repeat (the sender resends until it is acknowledged) must not
                // rewind one that is already running.
                let wants = !env.files.is_empty() && matches!(ack, Ack::Accepted { .. });
                let _ = self
                    .net
                    .send(self.frame_to(&from, Frame::DispatchAck { request_id: env.request_id.clone(), ack }))
                    .await;
                if wants {
                    self.xfers.want_request(&env.request_id).await;
                }
            }
            Frame::DispatchAck { request_id, ack } => {
                if let Some(row) = store::get_outbox(&self.db, &request_id).await? {
                    if self.sender_ok(&row, &from).await {
                        self.apply_ack(&request_id, ack).await?;
                    }
                }
            }
            Frame::Cancel { request_id } => {
                let status = match store::item_by_request(&self.db, &from, &request_id).await? {
                    None => "unknown".to_owned(),
                    Some(item) => self.stop_item(&item, true).await?,
                };
                store::audit(
                    &self.db,
                    Audit {
                        direction: "in",
                        event: "cancel".into(),
                        origin_hall: from.clone(),
                        request_id: request_id.clone(),
                        decision: status.clone(),
                        ..Audit::default()
                    },
                )
                .await?;
                let _ = self.net.send(self.frame_to(&from, Frame::CancelAck { request_id, status })).await;
                // Tell the sender the result now; a launch may be holding the tick.
                self.deliver().await?;
            }
            Frame::CancelAck { request_id, status } => {
                if let Some(row) = store::get_outbox(&self.db, &request_id).await? {
                    // Only "never heard of it" ends the row here; a real stop
                    // arrives as an Update that carries the result text.
                    if self.sender_ok(&row, &from).await && status == "unknown" {
                        store::update_outbox(&self.db, &request_id, "cancelled", "", None, None).await?;
                    }
                }
            }
            Frame::Update { request_id, status, result, files } => {
                let Some(row) = store::get_outbox(&self.db, &request_id).await? else {
                    return Ok(());
                };
                if !self.sender_ok(&row, &from).await {
                    return Ok(());
                }
                let mut note = String::new();
                let mut wants = false;
                // Result files are asked for once the update is on record; the
                // request is not over for `wait` until they are here.
                let refs = if files.is_empty() || is_terminal(&row.status) {
                    None
                } else {
                    match self.xfers.accept(&from, &request_id, "result", &files).await {
                        Ok((r, new)) => {
                            wants = new;
                            Some(serde_json::to_string(&r).unwrap_or_else(|_| "[]".into()))
                        }
                        Err(e) => {
                            note = format!("result files rejected: {}", e.message);
                            None
                        }
                    }
                };
                store::update_outbox(&self.db, &request_id, &status, &note, Some(&result), refs.as_deref()).await?;
                let _ = self.net.send(self.frame_to(&from, Frame::UpdateAck { request_id: request_id.clone(), status })).await;
                if wants {
                    self.xfers.want_request(&request_id).await;
                }
            }
            Frame::UpdateAck { request_id, status } => {
                store::ack_update(&self.db, &from, &request_id, &status).await?;
            }
            Frame::Query { qid, what } => {
                let data = self.answer(&what).await?;
                let _ = self.net.send(self.frame_to(&from, Frame::QueryReply { qid, data })).await;
            }
            Frame::QueryReply { qid, data } => {
                if let Some(tx) = self.queries.lock().unwrap().remove(&qid) {
                    let _ = tx.send(data);
                }
            }
            Frame::XferWant { xfer_id, offset, window, resync } => {
                self.xfers.on_want(&from, &xfer_id, offset, window, resync).await;
            }
            Frame::XferChunk { xfer_id, offset } => {
                self.xfers.on_chunk(&from, &xfer_id, offset, w.payload).await;
            }
            Frame::XferDone { xfer_id, status, reason } => {
                self.xfers.on_done(&from, &xfer_id, &status, &reason).await;
            }
            Frame::XferCancel { xfer_id, reason } => {
                self.xfers.on_cancel(&from, &xfer_id, &reason).await;
            }
            Frame::XferQuery { xfer_id } => {
                self.xfers.on_query(&from, &xfer_id).await;
            }
            // Proxied web traffic is the server's business, never the engine's.
            Frame::Http { .. }
            | Frame::HttpRes { .. }
            | Frame::WsOpen { .. }
            | Frame::WsOpened { .. }
            | Frame::WsData { .. }
            | Frame::WsClose { .. }
            | Frame::StreamReq { .. }
            | Frame::StreamRes { .. }
            | Frame::StreamData { .. }
            | Frame::StreamAck { .. }
            | Frame::StreamEnd { .. }
            | Frame::StreamAbort { .. } => {}
            Frame::Refused { request_id, code, reason } => {
                if let Some(row) = store::get_outbox(&self.db, &request_id).await? {
                    // The hall exists but is away: the request stays and goes
                    // out again with the next tick; anything else is final.
                    let status = if code == "offline" && row.status == "sending" { "sending" } else { "denied" };
                    store::update_outbox(&self.db, &request_id, status, &format!("{code}: {reason}"), None, None).await?;
                }
            }
        }
        Ok(())
    }

    async fn answer(&self, what: &str) -> Result<Value, HallError> {
        match what {
            "members" => Ok(json!(self.local_members().await?)),
            "halls" => {
                let me = self.me().await?;
                let online = self.net.online();
                let peers: Vec<_> = store::list_peers(&self.db).await?.into_iter()
                    .filter(|peer| peer.enabled && online.contains(&peer.name))
                    .map(|peer| json!({"hallId": peer.hall_id, "name": peer.name}))
                    .collect();
                Ok(json!({ "hallId": me.hall_id, "name": me.name, "role": me.role, "halls": online, "peers": peers }))
            }
            _ => Ok(Value::Null),
        }
    }

    /// Asks another hall and waits (bounded) for the matching reply.
    pub async fn query(&self, to: &str, what: &str) -> Result<Value, HallError> {
        let qid = uuid();
        let (tx, rx) = oneshot::channel();
        self.queries.lock().unwrap().insert(qid.clone(), tx);
        let sent = self
            .net
            .send(Wire::new(to, Frame::Query { qid: qid.clone(), what: what.into() }))
            .await;
        if let Err(e) = sent {
            self.queries.lock().unwrap().remove(&qid);
            return Err(e);
        }
        match tokio::time::timeout(Duration::from_secs(8), rx).await {
            Ok(Ok(v)) => Ok(v),
            _ => {
                self.queries.lock().unwrap().remove(&qid);
                Err(HallError::network("No answer from that hall"))
            }
        }
    }

    pub async fn local_members(&self) -> Result<Vec<Value>, HallError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};
        let head = self.runner.head().await?;
        let default_worker = self.runner.default_worker().await?;
        let rows = self
            .db
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT m.member_id,m.name,m.role,m.engine,
                    (SELECT t.status FROM hall_task t WHERE t.member_id=m.member_id
                     AND t.status IN ('queued','starting','running','awaiting_permission','cancel_requested')
                     ORDER BY CASE t.status WHEN 'awaiting_permission' THEN 0 WHEN 'running' THEN 1
                              WHEN 'cancel_requested' THEN 2 WHEN 'starting' THEN 3 ELSE 4 END LIMIT 1) AS task_status
                 FROM hall_member m WHERE m.enabled=1 ORDER BY m.name".to_owned(),
            ))
            .await
            .map_err(store::storage)?;
        Ok(rows
            .iter()
            .map(|r| {
                let id: String = r.try_get("", "member_id").unwrap_or_default();
                json!({
                    "memberId": id,
                    "activity": r.try_get::<Option<String>>("", "task_status").unwrap_or_default().unwrap_or_else(|| "idle".into()),
                    "name": r.try_get::<String>("", "name").unwrap_or_default(),
                    "role": r.try_get::<String>("", "role").unwrap_or_default(),
                    "engine": r.try_get::<String>("", "engine").unwrap_or_default(),
                    "isDefault": default_worker.as_deref() == Some(id.as_str()),
                    "isHead": head.as_deref() == Some(id.as_str()),
                })
            })
            .collect())
    }

    // ------------------------------------------------------------- stopping

    /// Ends an item. `by_sender`: the sender asked, so the result says so.
    /// Returns the item's status afterwards.
    pub async fn stop_item(&self, item: &Item, by_sender: bool) -> Result<String, HallError> {
        let (status, text) = if by_sender {
            ("stopped_by_sender", RESULT_STOPPED_BY_SENDER)
        } else {
            ("cancelled", RESULT_CANCELLED_HERE)
        };
        // Finish first: a run that ends by itself a moment later cannot
        // overwrite this, and the work it sent on is stopped too.
        let ended = store::finish_item(&self.db, &item.item_id, &["queued", "paused", "running"], status, text, "[]").await?;
        if !ended {
            return Ok(store::get_item(&self.db, &item.item_id).await?.status);
        }
        // Files of this request still on their way are not wanted any more.
        self.xfers.cancel_request(&item.request_id, Some(&item.origin_hall), "这项工作已停止").await;
        // Read after finishing: a launch that ends now can no longer attach its
        // task (it would end it itself), so this is the final answer.
        let task = store::get_item(&self.db, &item.item_id).await?.task_id;
        if let Some(task) = &task {
            // The whole process group goes with it; failure is logged, not hidden.
            if let Err(e) = self.runner.cancel(task).await {
                tracing::warn!("stopping run {task} failed: {}", e.message);
            }
        }
        for child in store::open_children(&self.db, &item.item_id).await? {
            store::request_outbox_cancel(&self.db, &child.request_id).await?;
        }
        store::audit(
            &self.db,
            Audit {
                direction: if item.origin_hall.is_empty() { "admin" } else { "in" },
                event: "item_stopped".into(),
                origin_hall: item.origin_hall.clone(),
                origin_member: item.origin_member.clone(),
                request_id: item.request_id.clone(),
                hops: item.hops,
                decision: status.into(),
                ..Audit::default()
            },
        )
        .await?;
        Ok(status.to_owned())
    }

    /// The sender's stop: marks the outbox row and tells the receiver.
    pub async fn cancel_sent(&self, request_id: &str) -> Result<Outbox, HallError> {
        let row = store::get_outbox(&self.db, request_id)
            .await?
            .ok_or_else(|| HallError::not_found("No such request"))?;
        if is_terminal(&row.status) {
            return Ok(row);
        }
        let me = self.me().await?;
        if row.target_hall == me.name {
            if let Some(item) = store::item_by_request(&self.db, &me.name, request_id).await? {
                self.stop_item(&item, true).await?;
                self.sync_local(&item.item_id).await?;
            }
        } else {
            store::request_outbox_cancel(&self.db, request_id).await?;
            self.xfers.cancel_request(request_id, None, super::xfer::SENDER_STOPPED).await;
            store::audit(
                &self.db,
                Audit {
                    direction: "out",
                    event: "cancel".into(),
                    origin_hall: me.name.clone(),
                    origin_member: row.origin_member.clone(),
                    target_hall: row.target_hall.clone(),
                    request_id: request_id.into(),
                    hops: row.hops,
                    decision: "sent".into(),
                    ..Audit::default()
                },
            )
            .await?;
            let _ = self.net.send(self.frame_to(&row.target_hall, Frame::Cancel { request_id: request_id.into() })).await;
        }
        store::get_outbox(&self.db, request_id).await?.ok_or_else(|| store::storage("outbox"))
    }

    // ----------------------------------------------------------------- tick

    /// After a forced stop or restart: whatever was running is `interrupted`.
    /// Nothing is run again; open cards die with the processes.
    pub async fn recover(&self) -> Result<usize, HallError> {
        let mut n = 0;
        for item in store::running_items(&self.db).await? {
            // The run has no process any more; make sure of the task too.
            if let Some(task) = &item.task_id {
                let _ = self.runner.cancel(task).await;
            }
            if store::finish_item(&self.db, &item.item_id, &["running"], "interrupted", "本堂重启或被强制停止，这项工作没有完成，也不会自动重跑", "[]").await? {
                n += 1;
                store::audit(
                    &self.db,
                    Audit {
                        direction: "admin",
                        event: "recovered".into(),
                        origin_hall: item.origin_hall.clone(),
                        request_id: item.request_id.clone(),
                        decision: "interrupted".into(),
                        ..Audit::default()
                    },
                )
                .await?;
            }
        }
        Ok(n)
    }

    /// Pushes everything that is waiting on time one step.
    pub async fn tick(&self) -> Result<(), HallError> {
        let n = self.ticks.fetch_add(1, Ordering::Relaxed) + 1;
        self.xfers.tick(n).await;
        if n.is_multiple_of(120) {
            self.uploads.gc().await;
        }
        self.follow_runs().await?;
        self.start_next().await?;
        self.deliver().await?;
        Ok(())
    }

    async fn follow_runs(&self) -> Result<(), HallError> {
        for item in store::running_items(&self.db).await? {
            let Some(task) = item.task_id.clone() else { continue };
            let state = match self.runner.state(&task).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("reading run {task} failed: {}", e.message);
                    continue;
                }
            };
            let RunState::Ended { end, text } = state else { continue };
            let status = match end {
                End::Done => "done",
                End::Failed | End::NeedsOwner => "failed",
                End::TimedOut => "timed_out",
                End::Cancelled => "cancelled",
                End::Interrupted => "interrupted",
            };
            // A reply the member sent wins over the run's last words.
            let fresh = store::get_item(&self.db, &item.item_id).await?;
            let result = if fresh.result.trim().is_empty() || end != End::Done { text } else { fresh.result.clone() };
            let files = fresh.result_files.clone();
            if store::finish_item(&self.db, &item.item_id, &["running"], status, &result, &files).await? {
                self.sync_local(&item.item_id).await?;
            }
        }
        Ok(())
    }

    pub(super) fn prompt_for(item: &Item) -> String {
        let files: Vec<super::model::FileRef> = serde_json::from_str(&item.files).unwrap_or_default();
        let mut p = format!(
            "来自 {}/{} 的委派（请求 {}，已转 {} 跳）\n标题：{}\n\n{}\n",
            item.origin_hall, item.origin_member, item.request_id, item.hops, item.title, item.body
        );
        if !files.is_empty() {
            p.push_str("\n附件（已保存在本机）：\n");
            for f in &files {
                p.push_str(&format!("- {}\n", f.path));
            }
        }
        p.push_str("\n做完后请用工具 hall_reply 交回结果（可附文件路径）。需要拆给本堂成员或转给其他堂时，用 hall_dispatch。");
        p
    }

    async fn start_next(&self) -> Result<(), HallError> {
        let Some(me) = store::identity(&self.db).await? else { return Ok(()) };
        if me.queue_paused {
            return Ok(());
        }
        let head = self.runner.default_worker().await?;
        // Steer first: it joins a turn that is running now and never waits.
        for item in store::list_items(&self.db, true, 500).await? {
            if item.mode != "steer" || item.status != "queued" || item.files_pending > 0 {
                continue;
            }
            let key = item.target_member.clone().or_else(|| head.clone());
            let runs = store::running_items(&self.db).await?;
            let mut candidates = runs.iter().filter(|run| run.target_member.clone().or_else(|| head.clone()) == key);
            if let Some(running) = candidates.next() {
                if candidates.next().is_none() {
                    if let Some(task) = &running.task_id {
                        if self.runner.steer(task, &Self::prompt_for(&item)).await.unwrap_or(false)
                            && store::finish_item(&self.db, &item.item_id, &["queued"], "steered", "已并入正在进行的回合", "[]").await?
                        {
                            self.sync_local(&item.item_id).await?;
                        }
                    }
                }
            }
        }
        for item in store::startable(&self.db, head.as_deref()).await? {
            let Some(member) = item.target_member.clone().or_else(|| head.clone()) else { continue };
            if self.runner.member_busy(&member).await.unwrap_or(true) {
                continue;
            }
            // `running` from here: the launch below can take long, and the
            // sender and a stop must see the work as started, not waiting.
            if !store::claim_item(&self.db, &item.item_id, &member).await? {
                continue;
            }
            self.sync_local(&item.item_id).await?;
            // Tell the sender now: the launch holds this tick for as long as it takes.
            self.deliver().await?;
            match self.runner.start_child(&member, &item.title, &Self::prompt_for(&item), &item.tier).await {
                Ok(task) => {
                    // Stopped while it launched: the stop could not reach a task
                    // that did not exist yet, so end it now.
                    if !store::attach_task(&self.db, &item.item_id, &task).await? {
                        let _ = self.runner.cancel(&task).await;
                    }
                }
                Err(e) => {
                    // Not retried by itself: a failed start is a result.
                    if store::finish_item(&self.db, &item.item_id, &["running"], "failed", &format!("无法开始：{}", e.message), "[]").await? {
                        self.sync_local(&item.item_id).await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Same-hall requests: copy the item's state into the outbox row now.
    pub(super) async fn sync_local(&self, item_id: &str) -> Result<(), HallError> {
        let item = store::get_item(&self.db, item_id).await?;
        let Some(me) = store::identity(&self.db).await? else { return Ok(()) };
        if item.origin_hall == me.name {
            // Result files are copied next to the sender's other received files,
            // so they stay readable after the member's folder changes.
            let refs: Vec<FileRef> = serde_json::from_str(&item.result_files).unwrap_or_default();
            let mut files = item.result_files.clone();
            if !refs.is_empty() {
                if let Ok(saved) = self.xfers.store_local(&me.name, &item.request_id, "result", &refs).await {
                    files = serde_json::to_string(&saved).unwrap_or(files);
                }
            }
            store::update_outbox(&self.db, &item.request_id, &item.status, "", Some(&item.result), Some(&files)).await?;
            store::ack_update(&self.db, &item.origin_hall, &item.request_id, "").await?;
        }
        Ok(())
    }

    async fn deliver(&self) -> Result<(), HallError> {
        let Some(me) = store::identity(&self.db).await? else { return Ok(()) };
        for row in store::pending_outbox(&self.db).await? {
            if row.target_hall == me.name || row.cancel_requested {
                continue;
            }
            let _ = self.send_dispatch(&row).await;
        }
        for row in store::outbox_cancels(&self.db).await? {
            if row.target_hall != me.name {
                let _ = self.net.send(self.frame_to(&row.target_hall, Frame::Cancel { request_id: row.request_id.clone() })).await;
            } else if let Some(item) = store::item_by_request(&self.db, &me.name, &row.request_id).await? {
                self.stop_item(&item, true).await?;
                self.sync_local(&item.item_id).await?;
            }
        }
        for item in store::unacked_updates(&self.db).await? {
            if item.origin_hall == me.name {
                self.sync_local(&item.item_id).await?;
                continue;
            }
            let refs: Vec<FileRef> = serde_json::from_str(&item.result_files).unwrap_or_default();
            self.xfers.ensure_send(&item.origin_hall, &item.request_id, "result", &refs).await?;
            let (result, files) = (item.result.clone(), refs.iter().map(FileRef::meta).collect::<Vec<_>>());
            let _ = self
                .net
                .send(self.frame_to(
                    &item.origin_hall,
                    Frame::Update { request_id: item.request_id.clone(), status: item.status.clone(), result, files },
                ))
                .await;
        }
        Ok(())
    }
}
