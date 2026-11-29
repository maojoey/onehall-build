//! JSON-RPC 2.0 over newline-delimited streams, the framing ACP uses on stdio.
//!
//! The transport is generic over the stream types so tests can run an agent
//! on an in-memory duplex pipe.
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

/// A JSON-RPC error object, from the agent or made locally.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// The agent closed its stdout or died.
pub const CODE_CLOSED: i64 = -32099;
/// A local timeout.
pub const CODE_TIMEOUT: i64 = -32098;
pub const CODE_METHOD_NOT_FOUND: i64 = -32601;
pub const CODE_INTERNAL: i64 = -32603;
/// ACP "authentication required".
pub const CODE_AUTH_REQUIRED: i64 = -32000;

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }
    pub fn closed(detail: impl Into<String>) -> Self {
        Self::new(CODE_CLOSED, detail)
    }
    /// `data.<key>` as a string.
    pub fn data_str(&self, key: &str) -> Option<&str> {
        self.data.as_ref()?.get(key)?.as_str().filter(|s| !s.is_empty())
    }
    /// claude-agent-acp: why Claude Code refused to start
    /// (`data.startupFailureReason`, e.g. `proxy_invalid`, `cwd_unavailable`,
    /// `sideload_flags_disabled`).
    pub fn startup_failure_reason(&self) -> Option<&str> {
        self.data_str("startupFailureReason")
    }
    /// codex-acp: `data.reason`, e.g. `thread_active_writer`.
    pub fn reason(&self) -> Option<&str> {
        self.data_str("reason")
    }
    pub fn is_closed(&self) -> bool {
        self.code == CODE_CLOSED
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)?;
        if let Some(reason) = self.startup_failure_reason().or_else(|| self.reason()) {
            write!(f, " [{reason}]")?;
        }
        Ok(())
    }
}
impl std::error::Error for RpcError {}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What the agent sends to us.
pub trait Incoming: Send + Sync + 'static {
    /// A notification (no reply expected). Called in wire order.
    fn notification(&self, method: String, params: Value) -> BoxFuture<()>;
    /// A request; the returned value is the reply. Runs in its own task.
    fn request(&self, method: String, params: Value) -> BoxFuture<Result<Value, RpcError>>;
    /// The stream ended.
    fn closed(&self) {}
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

#[derive(Clone)]
pub struct Rpc {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

impl Rpc {
    /// Start the reader and writer tasks. Must run inside a tokio runtime.
    pub fn connect<R, W>(reader: R, mut writer: W, incoming: Arc<dyn Incoming>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let rpc = Self { out: out.clone(), pending: pending.clone(), next: Arc::new(AtomicU64::new(1)), closed: closed.clone() };

        tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                // Logs and other noise on stdout are not messages.
                let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
                let method = message.get("method").and_then(Value::as_str).map(str::to_owned);
                let id = message.get("id").cloned().filter(|v| !v.is_null());
                match (method, id) {
                    (Some(method), Some(id)) => {
                        let params = message.get("params").cloned().unwrap_or(Value::Null);
                        let incoming = incoming.clone();
                        let out = out.clone();
                        tokio::spawn(async move {
                            let reply = match incoming.request(method, params).await {
                                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                Err(e) => {
                                    let mut error = json!({ "code": e.code, "message": e.message });
                                    if let Some(data) = e.data {
                                        error["data"] = data;
                                    }
                                    json!({ "jsonrpc": "2.0", "id": id, "error": error })
                                }
                            };
                            let _ = out.send(reply.to_string());
                        });
                    }
                    (Some(method), None) => {
                        let params = message.get("params").cloned().unwrap_or(Value::Null);
                        incoming.notification(method, params).await;
                    }
                    (None, Some(id)) => {
                        let Some(id) = id.as_u64() else { continue };
                        let Some(waiter) = pending.lock().unwrap().remove(&id) else { continue };
                        let result = match message.get("error") {
                            Some(error) => Err(RpcError {
                                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                                message: error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                data: error.get("data").cloned(),
                            }),
                            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = waiter.send(result);
                    }
                    (None, None) => {}
                }
            }
            closed.store(true, Ordering::SeqCst);
            let waiting: Vec<_> = pending.lock().unwrap().drain().collect();
            for (_, waiter) in waiting {
                let _ = waiter.send(Err(RpcError::closed("the agent closed the connection")));
            }
            incoming.closed();
        });
        rpc
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Send a request and wait for its answer.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.request_timeout(method, params, None).await
    }

    pub async fn request_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        if self.is_closed() {
            return Err(RpcError::closed("the agent closed the connection"));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if self.out.send(body.to_string()).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(RpcError::closed("the agent closed the connection"));
        }
        let waited = match timeout {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(r) => r,
                Err(_) => {
                    self.pending.lock().unwrap().remove(&id);
                    return Err(RpcError::new(CODE_TIMEOUT, format!("{method} timed out")));
                }
            },
            None => rx.await,
        };
        waited.unwrap_or_else(|_| Err(RpcError::closed("the agent closed the connection")))
    }

    /// Fire a notification.
    pub fn notify(&self, method: &str, params: Value) {
        let body = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let _ = self.out.send(body.to_string());
    }
}
