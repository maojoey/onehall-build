//! Web traffic through the relay. A browser talks to the headquarters only;
//! for a branch the headquarters sends the request down the branch's own
//! outbound link and the branch answers from where it is. A branch never
//! exposes an address.
//!
//! Two targets on a branch:
//! * `hall`: its own `/api/*` and `/cross/*`, called in process with its own
//!   token (which never leaves it);
//! * `codeg`: the stock Codeg web server beside it, with the Codeg token added
//!   on the branch (the browser never has it).
use crate::hub::Hub;
use axum::{body::Body, http::Request, response::Response, Router};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use onehall_core::cross::wire::Frame;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    oneshot, Semaphore,
};
use tower::ServiceExt;

pub const CODEG_TOKEN_PROTOCOL: &str = "codeg-token.";
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const WS_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 32 * 1024 * 1024;
/// Streamed bodies cross the relay in pieces of at most this many bytes, with
/// at most `CREDIT` of them unacknowledged: 4 MiB in flight, however big the
/// file or slow the link.
const PIECE: usize = 256 * 1024;
const CREDIT: usize = 16;
/// A side that hears nothing for this long gives the transfer up.
const STREAM_IDLE: Duration = Duration::from_secs(60);
const STREAM_HEADERS_UP: [&str; 8] =
    ["content-type", "content-length", "range", "if-range", "if-none-match", "accept", "accept-language", "user-agent"];
const STREAM_HEADERS_DOWN: [&str; 9] =
    ["content-type", "content-length", "etag", "content-range", "accept-ranges", "content-disposition", "cache-control", "last-modified", "location"];

/// The name the cookie carries for "this hall's own Codeg" (a peer cannot
/// have it: it is not a name the relay hands out for a branch).
pub const LOCAL: &str = "@local";
// Display names cannot contain control characters, so this internal key can
// never collide with an existing name-based route. It is not sent on the wire.
pub const HALL_ID_PREFIX: &str = "\0hall-id:";
pub fn hall_key(id: &str) -> String { format!("{HALL_ID_PREFIX}{id}") }

#[derive(Clone)]
pub struct Codeg {
    pub base: url::Url,
    pub token: String,
}

pub type Headers = Vec<(String, String)>;

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}
impl Reply {
    pub fn text(status: u16, text: &str) -> Self {
        Self { status, headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())], body: text.as_bytes().to_vec() }
    }
}

/// Something that comes back for an open socket.
#[derive(Debug)]
pub enum WsEvent {
    Opened { ok: bool, protocol: String, reason: String },
    Data { binary: bool, data: Vec<u8> },
    Close,
}

struct Entry<T> {
    /// The branch the request was sent to; nobody else may answer it.
    branch: String,
    tx: T,
}

pub struct Gateway {
    hub: Arc<Hub>,
    /// This hall's own `/api` and `/cross`, behind their bearer, and the token.
    local: OnceLock<Router>,
    local_token: String,
    codeg: Option<Codeg>,
    http: reqwest::Client,
    waiting: Mutex<HashMap<String, Entry<oneshot::Sender<Reply>>>>,
    /// Open sockets by request id: headquarters side (to the browser pump) and
    /// branch side (to the upstream pump).
    sockets: Mutex<HashMap<String, Entry<UnboundedSender<WsEvent>>>>,
    /// Streamed bodies (files) by request id, both ends.
    streams: Mutex<HashMap<String, Arc<Stream>>>,
}

enum Piece {
    Data(Vec<u8>),
    End,
    Abort,
}
/// One streamed request/answer as one end sees it.
struct Stream {
    /// Headquarters: the branch on the other end. Branch: empty.
    branch: String,
    /// Pieces this end may still send; the other end's acks add to it.
    credit: Semaphore,
    /// What the other end sent, for whoever reads it here.
    inbound: UnboundedSender<Piece>,
    /// Headquarters: where the branch's answer head goes.
    head: Mutex<Option<oneshot::Sender<(u16, Headers)>>>,
    /// The answer began: whatever of the request body is still unsent is not
    /// wanted (the branch refused early), so the sender lets go of it.
    answered: tokio::sync::Notify,
}

fn rid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

const REQUEST_HEADERS: [&str; 9] = [
    "accept",
    "accept-language",
    "content-type",
    "if-none-match",
    "if-modified-since",
    "range",
    "user-agent",
    "cache-control",
    "pragma",
];
const RESPONSE_HEADERS: [&str; 11] = [
    "content-type",
    "cache-control",
    "etag",
    "last-modified",
    "content-disposition",
    "location",
    "content-range",
    "accept-ranges",
    "content-language",
    "expires",
    "www-authenticate",
];

pub fn pick(headers: &Headers, allowed: &[&str]) -> Headers {
    headers
        .iter()
        .filter(|(k, _)| allowed.contains(&k.to_ascii_lowercase().as_str()))
        .cloned()
        .collect()
}
pub fn request_headers(h: &axum::http::HeaderMap) -> Headers {
    let all: Headers = h.iter().filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))).collect();
    pick(&all, &REQUEST_HEADERS)
}

impl Gateway {
    pub fn new(hub: Arc<Hub>, local_token: String, codeg: Option<Codeg>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .connect_timeout(Duration::from_secs(5))
            .timeout(HTTP_TIMEOUT)
            .build()
            .expect("http client");
        Arc::new(Self {
            hub,
            local: OnceLock::new(),
            local_token,
            codeg,
            http,
            waiting: Mutex::new(HashMap::new()),
            sockets: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
        })
    }
    /// The router that answers `/api/*` and `/cross/*` (set once, at start).
    pub fn set_local(&self, router: Router) {
        let _ = self.local.set(router);
    }

    // ----------------------------------------------------- headquarters side

    /// One HTTP request answered by `branch`.
    pub async fn http_to_branch(&self, branch: &str, target: &str, method: &str, path: &str, headers: Headers, body: &[u8]) -> Reply {
        let id = rid();
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id.clone(), Entry { branch: branch.to_owned(), tx });
        let sent = self
            .hub
            .to_branch(
                branch,
                Frame::Http {
                    rid: id.clone(),
                    target: target.into(),
                    method: method.into(),
                    path: path.into(),
                    headers,
                    body_b64: B64.encode(body),
                },
            )
            .await;
        if let Err(e) = sent {
            self.waiting.lock().unwrap().remove(&id);
            return Reply::text(502, &format!("分堂不在线：{}", e.message));
        }
        match tokio::time::timeout(HTTP_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            _ => {
                self.waiting.lock().unwrap().remove(&id);
                Reply::text(504, "分堂没有及时回答")
            }
        }
    }

    /// Opens a socket to the branch's Codeg. Returns the id, the events from
    /// the branch and the protocol Codeg chose.
    pub async fn ws_to_branch(
        &self,
        branch: &str,
        path: &str,
        protocols: Vec<String>,
    ) -> Result<(String, tokio::sync::mpsc::UnboundedReceiver<WsEvent>, String), String> {
        let id = rid();
        let (tx, mut rx) = unbounded_channel();
        self.sockets.lock().unwrap().insert(id.clone(), Entry { branch: branch.to_owned(), tx });
        let sent = self.hub.to_branch(branch, Frame::WsOpen { rid: id.clone(), path: path.into(), protocols }).await;
        if let Err(e) = sent {
            self.sockets.lock().unwrap().remove(&id);
            return Err(format!("分堂不在线：{}", e.message));
        }
        match tokio::time::timeout(WS_OPEN_TIMEOUT, rx.recv()).await {
            Ok(Some(WsEvent::Opened { ok: true, protocol, .. })) => Ok((id, rx, protocol)),
            Ok(Some(WsEvent::Opened { reason, .. })) => {
                self.sockets.lock().unwrap().remove(&id);
                Err(reason)
            }
            _ => {
                self.sockets.lock().unwrap().remove(&id);
                Err("分堂没有及时回答".into())
            }
        }
    }
    pub async fn ws_send(&self, branch: &str, id: &str, binary: bool, data: &[u8]) {
        let _ = self.hub.to_branch(branch, Frame::WsData { rid: id.into(), binary, data_b64: B64.encode(data) }).await;
    }
    pub async fn ws_close_to_branch(&self, branch: &str, id: &str) {
        self.sockets.lock().unwrap().remove(id);
        let _ = self.hub.to_branch(branch, Frame::WsClose { rid: id.into() }).await;
    }

    /// A frame from a branch (already stamped by the link): an answer.
    pub fn on_branch_frame(self: &Arc<Self>, from: &str, from_id: &str, frame: Frame, payload: Vec<u8>) {
        // Name-based routes are kept for older management callers. Browser
        // host bindings use the authenticated connection ID even during renames.
        let key = hall_key(from_id);
        let by_id = match &frame {
            Frame::HttpRes { rid, .. } => self.waiting.lock().unwrap().get(rid).is_some_and(|e| e.branch == key),
            Frame::WsOpened { rid, .. } | Frame::WsData { rid, .. } | Frame::WsClose { rid } => self.sockets.lock().unwrap().get(rid).is_some_and(|e| e.branch == key),
            _ => false,
        };
        self.on_branch_frame_for(if by_id { &key } else { from }, frame, payload);
    }
    fn on_branch_frame_for(self: &Arc<Self>, from: &str, frame: Frame, payload: Vec<u8>) {
        match frame {
            Frame::HttpRes { rid, status, headers, body_b64 } => {
                let entry = {
                    let mut w = self.waiting.lock().unwrap();
                    // Only the branch the request went to may answer it.
                    if w.get(&rid).is_some_and(|e| e.branch == from) { w.remove(&rid) } else { None }
                };
                if let Some(e) = entry {
                    let _ = e.tx.send(Reply { status, headers, body: B64.decode(body_b64).unwrap_or_default() });
                }
            }
            Frame::WsOpened { rid, ok, protocol, reason } => self.socket_event(from, &rid, WsEvent::Opened { ok, protocol, reason }),
            Frame::WsData { rid, binary, data_b64 } => {
                self.socket_event(from, &rid, WsEvent::Data { binary, data: B64.decode(data_b64).unwrap_or_default() })
            }
            Frame::WsClose { rid } => {
                let entry = {
                    let mut sockets = self.sockets.lock().unwrap();
                    if sockets.get(&rid).is_some_and(|e| e.branch == from) { sockets.remove(&rid) } else { None }
                };
                if let Some(entry) = entry { let _ = entry.tx.send(WsEvent::Close); }
            }
            Frame::StreamRes { rid, status, headers } => {
                let head = self.streams.lock().unwrap().get(&rid).filter(|s| s.branch == from).and_then(|s| s.head.lock().unwrap().take());
                if let Some(h) = head {
                    let _ = h.send((status, headers));
                }
                if let Some(s) = self.streams.lock().unwrap().get(&rid).filter(|s| s.branch == from) {
                    s.answered.notify_one();
                }
            }
            f @ (Frame::StreamData { .. } | Frame::StreamAck { .. } | Frame::StreamEnd { .. } | Frame::StreamAbort { .. }) => {
                self.stream_frame(Some(from), f, payload)
            }
            _ => {}
        }
    }
    fn socket_event(&self, from: &str, rid: &str, ev: WsEvent) {
        let tx = self.sockets.lock().unwrap().get(rid).filter(|e| e.branch == from).map(|e| e.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.send(ev);
        }
    }

    // ---------------------------------------------------------- branch side

    /// A frame from the headquarters: something to do.
    pub fn on_hq_frame(self: &Arc<Self>, frame: Frame, payload: Vec<u8>) {
        let me = self.clone();
        match frame {
            Frame::Http { rid, target, method, path, headers, body_b64 } => {
                tokio::spawn(async move {
                    let body = B64.decode(body_b64).unwrap_or_default();
                    let r = match target.as_str() {
                        "hall" => me.serve_local(&method, &path, &headers, body).await,
                        "codeg" => me.serve_codeg(&method, &path, &headers, body).await,
                        _ => Reply::text(400, "unknown target"),
                    };
                    let _ = me.hub.to_hq(Frame::HttpRes { rid, status: r.status, headers: r.headers, body_b64: B64.encode(r.body) }).await;
                });
            }
            Frame::WsOpen { rid, path, protocols } => {
                tokio::spawn(async move { me.serve_ws(rid, path, protocols).await });
            }
            Frame::StreamReq { rid, method, path, headers } => {
                // Registered here, in frame order: the first pieces of the body
                // can follow at once, before a spawned task would have run.
                let opened = me.open_stream(&rid, "");
                tokio::spawn(async move { me.serve_stream(rid, method, path, headers, opened).await });
            }
            f @ (Frame::StreamData { .. } | Frame::StreamAck { .. } | Frame::StreamEnd { .. } | Frame::StreamAbort { .. }) => {
                self.stream_frame(None, f, payload)
            }
            Frame::WsData { rid, binary, data_b64 } => {
                let tx = self.sockets.lock().unwrap().get(&rid).map(|e| e.tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.send(WsEvent::Data { binary, data: B64.decode(data_b64).unwrap_or_default() });
                }
            }
            Frame::WsClose { rid } => {
                let tx = self.sockets.lock().unwrap().remove(&rid).map(|e| e.tx);
                if let Some(tx) = tx {
                    let _ = tx.send(WsEvent::Close);
                }
            }
            _ => {}
        }
    }

    /// This hall's own API, in process, as the owner. Only `POST /api/*` and
    /// `POST /cross/*`: nothing else of this server is reachable this way.
    pub async fn serve_local(&self, method: &str, path: &str, headers: &Headers, body: Vec<u8>) -> Reply {
        let plain = path.split('?').next().unwrap_or("");
        if method != "POST" || !(plain.starts_with("/api/") || plain.starts_with("/cross/")) || plain.contains("..") {
            return Reply::text(403, "not allowed");
        }
        let Some(router) = self.local.get().cloned() else {
            return Reply::text(503, "not ready");
        };
        let mut req = Request::builder().method("POST").uri(path);
        for (k, v) in pick(headers, &["content-type"]) {
            req = req.header(k, v);
        }
        let req = match req.header("authorization", format!("Bearer {}", self.local_token)).body(Body::from(body)) {
            Ok(r) => r,
            Err(_) => return Reply::text(400, "bad request"),
        };
        match router.oneshot(req).await {
            Ok(res) => {
                let status = res.status().as_u16();
                let headers: Headers = res.headers().iter().filter(|(k, _)| k.as_str() == "content-type").filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))).collect();
                let body = axum::body::to_bytes(res.into_body(), MAX_BODY).await.map(|b| b.to_vec()).unwrap_or_default();
                Reply { status, headers, body }
            }
            Err(_) => Reply::text(500, "internal error"),
        }
    }

    fn codeg_url(&self, path: &str) -> Option<String> {
        let c = self.codeg.as_ref()?;
        Some(format!("{}{}", c.base.as_str().trim_end_matches('/'), path))
    }

    /// The Codeg beside this branch, with its token added here.
    pub async fn serve_codeg(&self, method: &str, path: &str, headers: &Headers, body: Vec<u8>) -> Reply {
        let (Some(c), Some(url)) = (self.codeg.as_ref(), self.codeg_url(path)) else {
            return Reply::text(502, "这个分堂没有配置 Codeg");
        };
        let Ok(m) = reqwest::Method::from_bytes(method.as_bytes()) else {
            return Reply::text(400, "bad method");
        };
        let mut req = self.http.request(m, url).bearer_auth(&c.token);
        for (k, v) in pick(headers, &REQUEST_HEADERS) {
            req = req.header(k, v);
        }
        if !body.is_empty() {
            req = req.body(body);
        }
        match req.send().await {
            Ok(res) => {
                let status = res.status().as_u16();
                let mut headers: Headers = res
                    .headers()
                    .iter()
                    .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
                    .collect();
                headers = pick(&headers, &RESPONSE_HEADERS);
                // Keep redirects on this origin.
                let base = c.base.as_str().trim_end_matches('/').to_owned();
                for (k, v) in headers.iter_mut() {
                    if k.eq_ignore_ascii_case("location") {
                        if let Some(rest) = v.strip_prefix(&base) {
                            *v = if rest.is_empty() { "/".into() } else { rest.to_owned() };
                        }
                    }
                }
                match res.bytes().await {
                    Ok(b) if b.len() <= MAX_BODY => Reply { status, headers, body: b.to_vec() },
                    Ok(_) => Reply::text(502, "response too large"),
                    Err(_) => Reply::text(502, "Codeg 回答中断"),
                }
            }
            Err(_) => Reply::text(502, "连不上这个分堂的 Codeg"),
        }
    }

    /// This hall has a Codeg of its own to show (`--codeg-url`).
    pub fn has_codeg(&self) -> bool {
        self.codeg.is_some()
    }

    /// A socket to the Codeg beside this process, with the Codeg token added
    /// here and the Origin of Codeg itself. Returns it and the protocol
    /// Codeg chose among those the browser offered (never the token's).
    pub async fn connect_codeg_ws(
        &self,
        path: &str,
        protocols: &[String],
    ) -> Result<(tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, String), String> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let (Some(c), Some(http_url)) = (self.codeg.as_ref(), self.codeg_url(path)) else {
            return Err("这个分堂没有配置 Codeg".into());
        };
        let url = http_url.replacen("http", "ws", 1);
        let mut req = url.as_str().into_client_request().map_err(|_| "bad url".to_owned())?;
        // What the browser offered, never a token of its own; ours is added.
        let mut offer: Vec<String> = protocols.iter().filter(|p| !p.starts_with(CODEG_TOKEN_PROTOCOL)).cloned().collect();
        let browser_offer = offer.clone();
        offer.push(format!("{CODEG_TOKEN_PROTOCOL}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&c.token)));
        if let Ok(v) = offer.join(", ").parse() {
            req.headers_mut().insert("sec-websocket-protocol", v);
        }
        let origin = c.base.as_str().trim_end_matches('/').to_owned();
        if let Ok(v) = origin.parse() {
            req.headers_mut().insert("origin", v);
        }
        let (socket, res) = tokio_tungstenite::connect_async(req).await.map_err(|_| "连不上这个分堂的 Codeg".to_owned())?;
        let chosen = res
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .filter(|p| browser_offer.contains(p))
            .unwrap_or_default();
        Ok((socket, chosen))
    }

    async fn serve_ws(self: Arc<Self>, rid: String, path: String, protocols: Vec<String>) {
        use tokio_tungstenite::tungstenite::Message as M;
        let fail = |reason: &str| Frame::WsOpened { rid: rid.clone(), ok: false, protocol: String::new(), reason: reason.into() };
        let (socket, chosen) = match self.connect_codeg_ws(&path, &protocols).await {
            Ok(opened) => opened,
            Err(reason) => {
                let _ = self.hub.to_hq(fail(&reason)).await;
                return;
            }
        };
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = unbounded_channel::<WsEvent>();
        self.sockets.lock().unwrap().insert(rid.clone(), Entry { branch: String::new(), tx });
        let _ = self.hub.to_hq(Frame::WsOpened { rid: rid.clone(), ok: true, protocol: chosen, reason: String::new() }).await;
        let down = {
            let me = self.clone();
            let rid = rid.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    let frame = match msg {
                        M::Text(t) => Frame::WsData { rid: rid.clone(), binary: false, data_b64: B64.encode(t.as_str()) },
                        M::Binary(b) => Frame::WsData { rid: rid.clone(), binary: true, data_b64: B64.encode(b) },
                        M::Close(_) => break,
                        _ => continue,
                    };
                    if me.hub.to_hq(frame).await.is_err() {
                        break;
                    }
                }
                let _ = me.hub.to_hq(Frame::WsClose { rid: rid.clone() }).await;
                me.sockets.lock().unwrap().remove(&rid);
            })
        };
        while let Some(ev) = rx.recv().await {
            let sent = match ev {
                WsEvent::Data { binary: false, data } => sink.send(M::Text(String::from_utf8_lossy(&data).into_owned().into())).await,
                WsEvent::Data { binary: true, data } => sink.send(M::Binary(data.into())).await,
                _ => break,
            };
            if sent.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
        down.abort();
        self.sockets.lock().unwrap().remove(&rid);
    }

    #[cfg(test)]
    pub(crate) fn knows_stream(&self, rid: &str) -> bool {
        self.streams.lock().unwrap().contains_key(rid)
    }

    /// The headquarters link closed: streams through it end now.
    pub fn hq_gone(&self) {
        self.drop_streams(|s| s.branch.is_empty());
    }
    fn drop_streams(&self, which: impl Fn(&Stream) -> bool) {
        let gone: Vec<Arc<Stream>> = {
            let mut m = self.streams.lock().unwrap();
            let ids: Vec<String> = m.iter().filter(|(_, s)| which(s)).map(|(k, _)| k.clone()).collect();
            ids.iter().filter_map(|k| m.remove(k)).collect()
        };
        for s in gone {
            s.credit.close();
            let _ = s.inbound.send(Piece::Abort);
        }
    }

    /// When a link drops, whatever was waiting on that branch ends now.
    pub fn branch_gone(&self, branch: &str) {
        self.drop_streams(|s| s.branch == branch);
        self.waiting.lock().unwrap().retain(|_, e| e.branch != branch);
        let mut s = self.sockets.lock().unwrap();
        s.retain(|_, e| {
            if e.branch == branch {
                let _ = e.tx.send(WsEvent::Close);
                false
            } else {
                true
            }
        });
    }
}

// ------------------------------------------------------------ streamed bodies

impl Gateway {
    /// A frame on the other end of a stream: `from` is the branch (headquarters
    /// side) or `None` (branch side, where only the headquarters can send).
    fn stream_frame(&self, from: Option<&str>, frame: Frame, payload: Vec<u8>) {
        let rid = match &frame {
            Frame::StreamData { rid, .. } | Frame::StreamAck { rid, .. } | Frame::StreamEnd { rid } | Frame::StreamAbort { rid } => rid.clone(),
            _ => return,
        };
        let st = self.streams.lock().unwrap().get(&rid).cloned();
        let Some(st) = st else { return };
        if from.is_some_and(|f| st.branch != f) {
            return;
        }
        match frame {
            Frame::StreamData { .. } => {
                let _ = st.inbound.send(Piece::Data(payload));
            }
            Frame::StreamAck { .. } => st.credit.add_permits(1),
            Frame::StreamEnd { .. } => {
                let _ = st.inbound.send(Piece::End);
            }
            _ => {
                self.streams.lock().unwrap().remove(&rid);
                st.credit.close();
                let _ = st.inbound.send(Piece::Abort);
            }
        }
    }

    /// One frame to the other end of `st` (`branch` empty: up to the headquarters).
    async fn tell(&self, branch: &str, frame: Frame, payload: Vec<u8>) -> bool {
        if branch.is_empty() {
            self.hub.to_hq_with(frame, payload).await.is_ok()
        } else {
            self.hub.to_branch_with(branch, frame, payload).await.is_ok()
        }
    }

    fn open_stream(&self, rid: &str, branch: &str) -> (Arc<Stream>, UnboundedReceiver<Piece>, oneshot::Receiver<(u16, Headers)>) {
        let (inbound, rx) = unbounded_channel();
        let (head_tx, head_rx) = oneshot::channel();
        let st = Arc::new(Stream {
            branch: branch.to_owned(),
            credit: Semaphore::new(CREDIT),
            inbound,
            head: Mutex::new(Some(head_tx)),
            answered: tokio::sync::Notify::new(),
        });
        self.streams.lock().unwrap().insert(rid.to_owned(), st.clone());
        (st, rx, head_rx)
    }

    /// What the other end sent, as a body; each piece is acknowledged as it is
    /// taken, which is what lets the other end send the next.
    fn body_from(self: &Arc<Self>, rid: String, st: Arc<Stream>, rx: UnboundedReceiver<Piece>) -> Body {
        let me = self.clone();
        let s = futures_util::stream::unfold((me, rid, st, rx, 0u64, false), |(me, rid, st, mut rx, mut seq, done)| async move {
            if done {
                return None;
            }
            match tokio::time::timeout(STREAM_IDLE, rx.recv()).await {
                Ok(Some(Piece::Data(d))) => {
                    me.tell(&st.branch, Frame::StreamAck { rid: rid.clone(), seq }, Vec::new()).await;
                    seq += 1;
                    Some((Ok(axum::body::Bytes::from(d)), (me, rid, st, rx, seq, false)))
                }
                Ok(Some(Piece::End)) => {
                    me.streams.lock().unwrap().remove(&rid);
                    None
                }
                _ => {
                    me.streams.lock().unwrap().remove(&rid);
                    Some((Err(std::io::Error::other("the transfer was cut")), (me, rid, st, rx, seq, true)))
                }
            }
        });
        Body::from_stream(s)
    }

    /// Sends `body` to the other end as pieces, then the end (or an abort).
    async fn pump_out(self: Arc<Self>, rid: String, st: Arc<Stream>, body: Body) {
        let mut data = body.into_data_stream();
        let mut seq = 0u64;
        let ok = 'run: loop {
            let next = tokio::select! {
                n = data.next() => n,
                // The branch answered before the body was all sent.
                _ = st.answered.notified() => return,
            };
            match next {
                Some(Ok(bytes)) => {
                    for piece in bytes.chunks(PIECE) {
                        let permit = tokio::select! {
                            p = tokio::time::timeout(STREAM_IDLE, st.credit.acquire()) => p,
                            _ = st.answered.notified() => return,
                        };
                        match permit {
                            Ok(Ok(permit)) => permit.forget(),
                            _ => break 'run false,
                        }
                        if !self.tell(&st.branch, Frame::StreamData { rid: rid.clone(), seq }, piece.to_vec()).await {
                            break 'run false;
                        }
                        seq += 1;
                    }
                }
                Some(Err(_)) => break false,
                None => break true,
            }
        };
        if ok {
            self.tell(&st.branch, Frame::StreamEnd { rid: rid.clone() }, Vec::new()).await;
        } else {
            self.tell(&st.branch, Frame::StreamAbort { rid: rid.clone() }, Vec::new()).await;
            self.streams.lock().unwrap().remove(&rid);
        }
    }

    // ----------------------------------------------------- headquarters side

    /// A request whose body goes to `branch` as it is read from the browser,
    /// and whose answer comes back as it is written by the branch: nothing is
    /// held whole in memory.
    pub async fn stream_to_branch(self: &Arc<Self>, branch: &str, method: &str, path: &str, headers: Headers, body: Body) -> Response {
        let id = rid();
        let (st, rx, head_rx) = self.open_stream(&id, branch);
        let req = Frame::StreamReq { rid: id.clone(), method: method.into(), path: path.into(), headers: pick(&headers, &STREAM_HEADERS_UP) };
        if let Err(e) = self.hub.to_branch(branch, req).await {
            self.streams.lock().unwrap().remove(&id);
            return plain(502, &format!("分堂不在线：{}", e.message));
        }
        tokio::spawn(self.clone().pump_out(id.clone(), st.clone(), body));
        // The branch answers once it has read what it needs; a long upload
        // keeps this open for as long as it runs.
        let head = match head_rx.await {
            Ok(h) => h,
            Err(_) => {
                self.streams.lock().unwrap().remove(&id);
                return plain(502, "分堂的连接断了");
            }
        };
        let mut res = Response::builder().status(head.0);
        for (k, v) in head.1 {
            res = res.header(k, v);
        }
        res.body(self.body_from(id, st, rx)).unwrap_or_else(|_| plain(502, "bad answer"))
    }

    // ---------------------------------------------------------- branch side

    async fn serve_stream(
        self: Arc<Self>,
        rid: String,
        method: String,
        path: String,
        headers: Headers,
        opened: (Arc<Stream>, UnboundedReceiver<Piece>, oneshot::Receiver<(u16, Headers)>),
    ) {
        let (st, rx, _) = opened;
        let body = self.body_from(rid.clone(), st.clone(), rx);
        let res = self.local_stream(&method, &path, &headers, body).await;
        let (parts, body) = res.into_parts();
        let down: Headers = parts
            .headers
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let head = Frame::StreamRes { rid: rid.clone(), status: parts.status.as_u16(), headers: pick(&down, &STREAM_HEADERS_DOWN) };
        if !self.tell("", head, Vec::new()).await {
            self.streams.lock().unwrap().remove(&rid);
            return;
        }
        self.clone().pump_out(rid.clone(), st, body).await;
        self.streams.lock().unwrap().remove(&rid);
    }

    /// This hall's file endpoints (`/files/*`), in process, as the owner, with
    /// the body passed on as it comes. Nothing else of the server is reachable
    /// this way.
    pub async fn local_stream(&self, method: &str, path: &str, headers: &Headers, body: Body) -> Response {
        let plain_path = path.split('?').next().unwrap_or("");
        if !matches!(method, "GET" | "HEAD" | "PUT" | "POST" | "DELETE") || !plain_path.starts_with("/files/") || plain_path.contains("..") {
            return plain(403, "not allowed");
        }
        let Some(router) = self.local.get().cloned() else {
            return plain(503, "not ready");
        };
        let mut req = Request::builder().method(method).uri(path);
        for (k, v) in pick(headers, &STREAM_HEADERS_UP) {
            req = req.header(k, v);
        }
        let req = match req.header("authorization", format!("Bearer {}", self.local_token)).body(body) {
            Ok(r) => r,
            Err(_) => return plain(400, "bad request"),
        };
        match router.oneshot(req).await {
            Ok(res) => res,
            Err(_) => plain(500, "internal error"),
        }
    }
}

fn plain(status: u16, text: &str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(text.to_owned()))
        .expect("plain response")
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[tokio::test]
    async fn another_authenticated_machine_cannot_close_an_id_bound_socket_even_if_it_knows_the_id() {
        let db = onehall_store::testing::fresh_in_memory_db().await.conn;
        let gateway = Gateway::new(Hub::new(db), String::new(), None);
        let (tx, mut rx) = unbounded_channel();
        gateway.sockets.lock().unwrap().insert("known-rid".into(), Entry { branch: hall_key("machine-a"), tx });
        gateway.on_branch_frame("same-name", "machine-b", Frame::WsClose { rid: "known-rid".into() }, Vec::new());
        assert!(gateway.sockets.lock().unwrap().contains_key("known-rid"));
        assert!(rx.try_recv().is_err());
        gateway.on_branch_frame("renamed", "machine-a", Frame::WsClose { rid: "known-rid".into() }, Vec::new());
        assert!(!gateway.sockets.lock().unwrap().contains_key("known-rid"));
        assert!(matches!(rx.recv().await, Some(WsEvent::Close)));
    }
}
