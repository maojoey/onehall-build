//! The link between halls. A branch dials the headquarters (`/relay/ws`) with
//! its trust credential and keeps the connection; the headquarters stamps the
//! sender on every frame and routes by hall name. Nothing here decides who
//! may send what: the receiving hall's engine does.
use async_trait::async_trait;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use onehall_core::{
    cross::{
        engine::{Engine, Net},
        store::{self, Audit},
        wire::{Frame, Wire},
    },
    error::HallError,
};
use sea_orm::DatabaseConnection;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::sync::{mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender}, oneshot};

/// What goes down a socket.
pub enum Out {
    Text(String),
    Bin(Vec<u8>),
    Ping(Vec<u8>),
}
impl Out {
    fn len(&self) -> usize {
        match self {
            Out::Text(t) => t.len(),
            Out::Bin(b) | Out::Ping(b) => b.len(),
        }
    }
}

/// A connection's two lanes: control frames (dispatch, stop, status, acks)
/// and bulk ones (file chunks, streamed bodies). The writer takes control
/// first, so a big transfer never holds a stop behind it for more than the
/// one piece already on the wire.
#[derive(Clone)]
pub struct Tx {
    ctl: UnboundedSender<Out>,
    bulk: UnboundedSender<Out>,
}
pub struct Lanes {
    ctl: UnboundedReceiver<Out>,
    bulk: UnboundedReceiver<Out>,
    /// Test and acceptance aid: bytes per second the writer lets through.
    throttle: Option<u64>,
}
impl Tx {
    fn pair(throttle: Option<u64>) -> (Tx, Lanes) {
        let (ctl, c) = unbounded_channel();
        let (bulk, b) = unbounded_channel();
        (Tx { ctl, bulk }, Lanes { ctl: c, bulk: b, throttle })
    }
    fn send(&self, w: &Wire) -> Result<(), ()> {
        let bin = !w.payload.is_empty();
        let out = if bin {
            Out::Bin(w.encode_binary().ok_or(())?)
        } else {
            Out::Text(w.encode_text().ok_or(())?)
        };
        let lane = if w.frame.is_bulk() { &self.bulk } else { &self.ctl };
        lane.send(out).map_err(|_| ())
    }
}
impl Lanes {
    /// The next thing to write; `None` when the connection is let go.
    async fn next(&mut self) -> Option<Out> {
        let out = tokio::select! {
            biased;
            m = self.ctl.recv() => m,
            m = self.bulk.recv() => m,
        };
        if let (Some(o), Some(bps)) = (&out, self.throttle) {
            // Counted before the write: the piece costs its time on the wire.
            tokio::time::sleep(Duration::from_secs_f64(o.len() as f64 / bps as f64)).await;
        }
        out
    }
}

/// Parsed from `ONEHALL_RELAY_THROTTLE_BPS` (acceptance tests only).
fn throttle_from_env() -> Option<u64> {
    std::env::var("ONEHALL_RELAY_THROTTLE_BPS").ok()?.trim().parse().ok().filter(|b| *b > 0)
}

pub struct Hub {
    db: DatabaseConnection,
    engine: OnceLock<Arc<Engine>>,
    pub(crate) maintenance: OnceLock<Arc<crate::maintenance::Maintenance>>,
    /// Headquarters: connected branches by name.
    conns: Mutex<HashMap<String, (u64, String, Tx)>>,
    /// Branch: the open connection to the headquarters.
    uplink: Mutex<Option<(u64, Tx)>>,
    hq_version: Mutex<Option<(u64, String, store::Link)>>,
    version_probe: tokio::sync::Mutex<()>,
    pong: Mutex<Option<VersionProbe>>,
    counter: AtomicU64,
    /// How long a branch waits before dialling the headquarters again.
    retry: Duration,
    pub(crate) gateway: OnceLock<Arc<crate::gateway::Gateway>>,
    /// Branch: the headquarters' name, from its greeting.
    hq_name: Mutex<Option<String>>,
    /// File frames are handled one at a time, in the order they arrived.
    xfer_q: OnceLock<UnboundedSender<Wire>>,
    throttle: Option<u64>,
}

struct VersionProbe {
    connection: u64,
    ping: [u8; 16],
    ready: oneshot::Sender<()>,
}

impl Hub {
    pub fn new(db: DatabaseConnection) -> Arc<Self> {
        Self::with_retry(db, Duration::from_secs(2))
    }
    pub fn with_retry(db: DatabaseConnection, retry: Duration) -> Arc<Self> {
        Arc::new(Self {
            retry,
            gateway: OnceLock::new(),
            hq_name: Mutex::new(None),
            xfer_q: OnceLock::new(),
            throttle: throttle_from_env(),
            db,
            engine: OnceLock::new(),
            maintenance: OnceLock::new(),
            conns: Mutex::new(HashMap::new()),
            uplink: Mutex::new(None),
            hq_version: Mutex::new(None),
            version_probe: tokio::sync::Mutex::new(()),
            pong: Mutex::new(None),
            counter: AtomicU64::new(1),
        })
    }
    /// Headquarters: drop a branch's connection (it was disabled or renamed).
    /// The branch dials again; whether that is let in is decided at the door.
    pub fn kick(&self, name: &str) -> bool {
        self.conns.lock().unwrap().remove(name).is_some()
    }
    pub fn attach(&self, engine: Arc<Engine>) {
        if self.engine.set(engine.clone()).is_ok() {
            let (tx, mut rx) = unbounded_channel::<Wire>();
            let _ = self.xfer_q.set(tx);
            let maintenance = self.maintenance.get().cloned();
            tokio::spawn(async move {
                while let Some(w) = rx.recv().await {
                    deliver(&engine, maintenance.as_deref(), w).await;
                }
            });
        }
    }
    pub fn attach_maintenance(&self, maintenance: Arc<crate::maintenance::Maintenance>) {
        let _ = self.maintenance.set(maintenance);
    }
    /// Test aid: the same hub with a throttled writer.
    #[cfg(test)]
    pub fn throttled(mut self: Arc<Self>, bps: u64) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("hub not shared yet").throttle = Some(bps);
        self
    }
    pub fn attach_gateway(&self, gateway: Arc<crate::gateway::Gateway>) {
        let _ = self.gateway.set(gateway);
    }
    /// Headquarters: names of the branches connected now.
    pub fn connected(&self) -> Vec<String> {
        let mut v: Vec<String> = self.conns.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }
    pub fn connected_id(&self, id: &str) -> bool {
        self.conns.lock().unwrap().values().any(|(_, peer_id, _)| peer_id == id)
    }

    /// Only the greeting of the current authenticated uplink can set this.
    pub async fn hq_version(&self) -> Option<String> {
        let link = store::load_link(&self.db).await.ok()??;
        let uplink = self.uplink.lock().unwrap();
        let id = uplink.as_ref()?.0;
        self.hq_version.lock().unwrap().as_ref()
            .filter(|(connection, _, known)| *connection == id && same_link(known, &link))
            .map(|(_, version, _)| version.clone())
    }

    pub async fn probe_hq_version(&self) -> Option<String> {
        let _one_probe = self.version_probe.lock().await;
        let version = self.hq_version().await?;
        let (connection, tx) = self.uplink.lock().unwrap().as_ref()?.clone();
        let ping = *uuid::Uuid::new_v4().as_bytes();
        let (ready, reply) = oneshot::channel();
        *self.pong.lock().unwrap() = Some(VersionProbe { connection, ping, ready });
        let acknowledged = tx.ctl.send(Out::Ping(ping.to_vec())).is_ok()
            && matches!(tokio::time::timeout(Duration::from_secs(3), reply).await, Ok(Ok(())));
        self.pong.lock().unwrap().take();
        if acknowledged && self.uplink.lock().unwrap().as_ref().is_some_and(|(id, _)| *id == connection) {
            return self.hq_version().await.filter(|current| *current == version);
        }
        None
    }

    /// Headquarters: a gateway frame to one connected branch.
    pub async fn to_branch(&self, name: &str, frame: Frame) -> Result<(), HallError> {
        self.to_branch_with(name, frame, Vec::new()).await
    }
    pub async fn to_branch_with(&self, name: &str, frame: Frame, payload: Vec<u8>) -> Result<(), HallError> {
        let me = store::identity(&self.db).await?.ok_or_else(|| HallError::configuration_missing("Set this hall's name first"))?;
        let connection = {
            let conns = self.conns.lock().unwrap();
            if let Some(id) = name.strip_prefix(crate::gateway::HALL_ID_PREFIX) {
                conns.iter().find(|(_, (_, peer_id, _))| peer_id == id).map(|(name, (_, _, tx))| (name.clone(), tx.clone()))
            } else { conns.get(name).map(|(_, _, tx)| (name.to_owned(), tx.clone())) }
        };
        let (address, tx) = connection.ok_or_else(|| HallError::network("That branch is not connected"))?;
        let mut w = Wire::new(address, frame).with_payload(payload);
        w.from = me.name;
        w.from_id = me.hall_id;
        tx.send(&w).map_err(|_| HallError::network("That branch just disconnected"))
    }
    /// Branch: a gateway frame up to the headquarters.
    pub async fn to_hq(&self, frame: Frame) -> Result<(), HallError> {
        self.to_hq_with(frame, Vec::new()).await
    }
    pub async fn to_hq_with(&self, frame: Frame, payload: Vec<u8>) -> Result<(), HallError> {
        let me = store::identity(&self.db).await?.ok_or_else(|| HallError::configuration_missing("Set this hall's name first"))?;
        let tx = self.uplink.lock().unwrap().as_ref().map(|(_, t)| t.clone());
        let tx = tx.ok_or_else(|| HallError::network("Not connected to the headquarters"))?;
        let mut w = Wire::new(onehall_core::cross::engine::HQ_ALIAS, frame).with_payload(payload);
        w.from = me.name;
        w.from_id = me.hall_id;
        tx.send(&w).map_err(|_| HallError::network("The headquarters link just closed"))
    }
    fn deliver_local(&self, w: Wire) {
        if w.frame.is_xfer() {
            if let Some(q) = self.xfer_q.get() {
                let _ = q.send(w);
            }
        } else if let Some(e) = self.engine.get().cloned() {
            let maintenance = self.maintenance.get().cloned();
            tokio::spawn(async move { deliver(&e, maintenance.as_deref(), w).await });
        }
    }
    /// A hall is (back) on the link: files that were on their way go on.
    fn link_up(&self) {
        if let Some(e) = self.engine.get().cloned() {
            let maintenance = self.maintenance.get().cloned();
            tokio::spawn(async move {
                let _activity = if let Some(maintenance) = &maintenance {
                    let Some(guard) = maintenance.activity().await else { return; };
                    Some(guard)
                } else { None };
                e.link_up().await;
            });
        }
    }

    /// Headquarters routing; `w.from` is already the authenticated sender.
    async fn route(&self, hq_name: &str, w: Wire) -> Result<(), HallError> {
        if w.frame.is_gateway() {
            // Web traffic goes between the headquarters and one branch only.
            if w.to == hq_name || w.to == onehall_core::cross::engine::HQ_ALIAS {
                if let Some(g) = self.gateway.get() {
                    g.on_branch_frame(&w.from, &w.from_id, w.frame, w.payload);
                }
            }
            return Ok(());
        }
        if w.to == hq_name || w.to == onehall_core::cross::engine::HQ_ALIAS {
            self.deliver_local(w);
            return Ok(());
        }
        let tx = self.conns.lock().unwrap().get(&w.to).map(|(_, _, t)| t.clone());
        match tx {
            Some(tx) => tx.send(&w).map_err(|_| HallError::network("That hall just disconnected")),
            None => {
                // Tell the sender at once instead of letting it wait. A branch
                // that is registered but away is "offline": the sender keeps the
                // request and sends it again; a name nobody registered is final.
                if let Frame::Dispatch { env } = &w.frame {
                    let registered = store::list_peers(&self.db)
                        .await
                        .map(|p| p.iter().any(|p| p.enabled && p.name == w.to))
                        .unwrap_or(false);
                    let (code, reason) = if registered {
                        ("offline", format!("{} is not connected right now", w.to))
                    } else {
                        ("unknown_hall", format!("No hall named {} is known here", w.to))
                    };
                    let mut back = Wire::new(
                        w.from.clone(),
                        Frame::Refused { request_id: env.request_id.clone(), code: code.into(), reason },
                    );
                    back.from = hq_name.to_owned();
                    if w.from == hq_name {
                        self.deliver_local(back);
                    } else if let Some((_, _, t)) = self.conns.lock().unwrap().get(&w.from) {
                        let _ = t.send(&back);
                    }
                }
                Err(HallError::network("No such hall is connected"))
            }
        }
    }

    /// One accepted branch connection, until it closes.
    async fn serve_peer(self: Arc<Self>, peer_id: String, name: String, socket: WebSocket) {
        let id = self.counter.fetch_add(1, Ordering::SeqCst);
        let (mut sink, mut stream) = socket.split();
        let (tx, mut lanes) = Tx::pair(self.throttle);
        let hq_name = match store::identity(&self.db).await {
            Ok(Some(i)) => i.name,
            _ => return,
        };
        let hq_id = match store::identity(&self.db).await {
            Ok(Some(i)) => i.hall_id,
            _ => return,
        };
        let mut hello = Wire::new(name.clone(), Frame::Hello {
            name: hq_name.clone(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        });
        hello.from = hq_name.clone();
        hello.from_id = hq_id.clone();
        let _ = tx.send(&hello);
        // A newer connection replaces the old one.
        self.conns.lock().unwrap().insert(name.clone(), (id, peer_id.clone(), tx));
        let _ = store::audit(&self.db, Audit::admin_for("peer_connected", &name, "")).await;
        self.link_up();
        let mut writer = tokio::spawn(async move {
            while let Some(out) = lanes.next().await {
                let m = match out {
                    Out::Text(t) => Message::Text(t.into()),
                    Out::Bin(b) => Message::Binary(b.into()),
                    Out::Ping(b) => Message::Ping(b.into()),
                };
                if sink.send(m).await.is_err() {
                    return;
                }
            }
            // Replaced by a newer connection, or kicked: tell this one.
            let _ = sink.send(Message::Close(None)).await;
        });
        loop {
            tokio::select! {
                // The writer ends when this connection is no longer the live one.
                _ = &mut writer => break,
                msg = stream.next() => {
                    let Some(Ok(msg)) = msg else { break };
                    let parsed = match msg {
                        Message::Text(t) => serde_json::from_str::<Wire>(t.as_str()).ok(),
                        Message::Binary(b) => Wire::decode_binary(&b),
                        Message::Close(_) => break,
                        _ => None,
                    };
                    if let Some(mut w) = parsed {
                        // The link decides who this is, not the frame.
                        w.from = name.clone();
                        w.from_id = peer_id.clone();
                        let _ = self.route(&hq_name, w).await;
                    }
                }
            }
        }
        writer.abort();
        let gone = {
            let mut conns = self.conns.lock().unwrap();
            // Kicked (nobody holds the name) counts as gone too; a newer
            // connection of the same branch is not ours to end.
            let mine = conns.get(&name).is_none_or(|(cid, _, _)| *cid == id);
            if mine {
                conns.remove(&name);
            }
            mine
        };
        if gone {
            if let Some(g) = self.gateway.get() {
                g.branch_gone(&name);
            }
        }
        // A different machine can already own the old display name. That
        // must not keep the disconnected machine's ID sockets alive.
        if !self.connected_id(&peer_id) {
            if let Some(g) = self.gateway.get() {
                g.branch_gone(&crate::gateway::hall_key(&peer_id));
            }
        }
    }

    /// The branch's side: dial, serve, reconnect, forever.
    pub fn spawn_client(self: &Arc<Self>) {
        let hub = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = hub.dial_once().await {
                    tracing::debug!("headquarters link: {e}");
                }
                tokio::time::sleep(hub.retry).await;
            }
        });
    }

    async fn dial_once(self: &Arc<Self>) -> Result<(), String> {
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as M};
        let Some(link) = store::load_link(&self.db).await.map_err(|e| e.message)?.filter(|l| l.enabled) else {
            return Ok(());
        };
        let mut url = url::Url::parse(&link.hq_url).map_err(|e| e.to_string())?;
        if url.path() == "/" || url.path().is_empty() {
            url.set_path("/relay/ws");
        }
        let mut req = url.as_str().into_client_request().map_err(|e| e.to_string())?;
        req.headers_mut().insert("authorization", format!("Bearer {}", link.secret).parse().map_err(|_| "bad secret")?);
        req.headers_mut().insert("x-hall-id", link.hall_id.parse().map_err(|_| "bad hall id")?);
        let (socket, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| e.to_string())?;
        let id = self.counter.fetch_add(1, Ordering::SeqCst);
        let (mut sink, mut stream) = socket.split();
        let (tx, mut lanes) = Tx::pair(self.throttle);
        *self.uplink.lock().unwrap() = Some((id, tx));
        let mut writer = tokio::spawn(async move {
            while let Some(out) = lanes.next().await {
                let m = match out {
                    Out::Text(t) => M::Text(t.into()),
                    Out::Bin(b) => M::Binary(b.into()),
                    Out::Ping(b) => M::Ping(b.into()),
                };
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        self.link_up();
        let mut first_frame = true;
        loop {
            let Some(Ok(msg)) = (tokio::select! {
                _ = &mut writer => None,
                msg = stream.next() => msg,
            }) else { break; };
            let parsed = match msg {
                M::Text(t) => serde_json::from_str::<Wire>(t.as_str()).ok(),
                M::Binary(b) => Wire::decode_binary(&b),
                M::Pong(bytes) => {
                    let mut pending = self.pong.lock().unwrap();
                    if pending.as_ref().is_some_and(|p| p.connection == id && bytes.as_ref() == p.ping) {
                        if let Some(p) = pending.take() { let _ = p.ready.send(()); }
                    }
                    None
                }
                M::Close(_) => break,
                _ => None,
            };
            let Some(w) = parsed else { continue };
            if let Frame::Hello { name, version } = &w.frame {
                if !first_frame {
                    continue;
                }
                *self.hq_name.lock().unwrap() = Some(name.clone());
                // The relay queues this greeting before exposing the connection
                // to peers. Its recipient is this branch's registered name.
                if let (Ok(Some(current)), Ok(Some(me))) = (
                    store::load_link(&self.db).await,
                    store::identity(&self.db).await,
                ) {
                    let unchanged = same_link(&link, &current);
                    if unchanged && me.role == "branch" {
                        *self.hq_version.lock().unwrap() = version.as_ref().map(|v| (id, v.clone(), link.clone()));
                        if me.name != w.to {
                            if let Err(error) = store::set_identity(&self.db, &w.to, "branch").await {
                                tracing::warn!("branch could not adopt registered name: {}", error.message);
                            }
                        }
                    }
                }
            }
            first_frame = false;
            if w.frame.is_gateway() {
                // Only the headquarters may ask a branch for web traffic.
                let from_hq = self.hq_name.lock().unwrap().as_deref() == Some(w.from.as_str());
                if let (true, Some(g)) = (from_hq, self.gateway.get()) {
                    g.on_hq_frame(w.frame, w.payload);
                }
            } else {
                self.deliver_local(w);
            }
        }
        writer.abort();
        {
            let mut up = self.uplink.lock().unwrap();
            if up.as_ref().is_some_and(|(uid, _)| *uid == id) {
                *up = None;
                *self.hq_version.lock().unwrap() = None;
            }
        }
        if let Some(g) = self.gateway.get() {
            g.hq_gone();
        }
        Ok(())
    }
}

fn same_link(known: &store::Link, current: &store::Link) -> bool {
    current.enabled && known.hall_id == current.hall_id
        && known.hq_url == current.hq_url && known.secret == current.secret
}

async fn deliver(engine: &Engine, maintenance: Option<&crate::maintenance::Maintenance>, wire: Wire) {
    let _activity = if let Some(maintenance) = maintenance {
        let Some(guard) = maintenance.activity().await else {
            // Withhold the acknowledgement. The durable sender will retry
            // after the link reconnects or after an abandoned update.
            return;
        };
        Some(guard)
    } else { None };
    engine.on_wire(wire).await;
}

#[async_trait]
impl Net for Hub {
    async fn send(&self, mut w: Wire) -> Result<(), HallError> {
        let me = store::identity(&self.db)
            .await?
            .ok_or_else(|| HallError::configuration_missing("Set this hall's name first"))?;
        w.from = me.name.clone();
        w.from_id = me.hall_id.clone();
        if me.role == "hq" {
            return self.route(&me.name, w).await;
        }
        let tx = self.uplink.lock().unwrap().as_ref().map(|(_, t)| t.clone());
        tx.ok_or_else(|| HallError::network("Not connected to the headquarters"))?
            .send(&w)
            .map_err(|_| HallError::network("The headquarters link just closed"))
    }
    fn online(&self) -> Vec<String> {
        let mut v: Vec<String> = self.conns.lock().unwrap().keys().cloned().collect();
        if self.uplink.lock().unwrap().is_some() {
            v.push(onehall_core::cross::engine::HQ_ALIAS.to_owned());
        }
        v.sort();
        v
    }
}

/// `GET /relay/ws`: not behind the owner token; the branch's secret decides.
pub async fn relay_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Extension(hub): Extension<Arc<Hub>>,
) -> Response {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let id = headers.get("x-hall-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let identity = store::identity(&hub.db).await.ok().flatten();
    if identity.as_ref().map(|i| i.role.as_str()) != Some("hq") {
        return StatusCode::NOT_FOUND.into_response();
    }
    match store::authenticate_peer(&hub.db, id, secret).await {
        Ok(Some((peer_id, name))) => ws
            .max_message_size(64 * 1024 * 1024)
            .on_upgrade(move |socket| hub.serve_peer(peer_id, name, socket)),
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

#[cfg(test)]
impl Hub {
    pub(crate) fn conn_id(&self, name: &str) -> Option<u64> {
        self.conns.lock().unwrap().get(name).map(|(id, _, _)| *id)
    }
    pub(crate) fn uplink_up(&self) -> bool {
        self.uplink.lock().unwrap().is_some()
    }
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
