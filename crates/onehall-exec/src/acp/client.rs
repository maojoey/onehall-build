//! Typed ACP calls on top of [`Rpc`].
use super::rpc::{Incoming, Rpc, RpcError, CODE_METHOD_NOT_FOUND};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

/// Why a prompt turn stopped (`session/prompt` response `stopReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    /// A value this client does not know; treated as a normal end.
    Other,
}

impl StopReason {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `reject_once`, `reject_always`.
    pub kind: String,
}

/// An agent's `session/request_permission`.
#[derive(Debug, Clone)]
pub struct PermissionRequest {
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub title: Option<String>,
    /// The ACP tool kind: `read`, `edit`, `delete`, `move`, `search`,
    /// `execute`, `think`, `fetch`, `other`.
    pub tool_kind: Option<String>,
    pub options: Vec<PermissionOption>,
    pub raw: Value,
}

impl PermissionRequest {
    pub fn parse(params: &Value) -> Self {
        let call = params.get("toolCall");
        let text = |v: Option<&Value>, key: &str| {
            v.and_then(|c| c.get(key)).and_then(Value::as_str).map(str::to_owned)
        };
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|o| {
                        Some(PermissionOption {
                            id: o.get("optionId")?.as_str()?.to_owned(),
                            name: o.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            kind: o.get("kind").and_then(Value::as_str).unwrap_or_default().to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            session_id: params.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_owned(),
            tool_call_id: text(call, "toolCallId"),
            title: text(call, "title"),
            tool_kind: text(call, "kind"),
            options,
            raw: params.clone(),
        }
    }

    /// The first option of one of `kinds`, in the order of `kinds`.
    pub fn option_of(&self, kinds: &[&str]) -> Option<&PermissionOption> {
        kinds.iter().find_map(|k| self.options.iter().find(|o| o.kind == *k))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionReply {
    Select(String),
    Cancelled,
}

impl PermissionReply {
    fn to_result(&self) -> Value {
        match self {
            Self::Select(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
            Self::Cancelled => json!({ "outcome": { "outcome": "cancelled" } }),
        }
    }
}

/// The answer to an `elicitation/create` question.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationReply {
    Decline,
    Cancel,
    Accept(Value),
}

impl ElicitationReply {
    fn to_result(&self) -> Value {
        match self {
            Self::Decline => json!({ "action": "decline" }),
            Self::Cancel => json!({ "action": "cancel" }),
            Self::Accept(content) => json!({ "action": "accept", "content": content }),
        }
    }
}

/// What the agent asks of us while a session runs.
#[async_trait]
pub trait ClientHandler: Send + Sync + 'static {
    /// `session/update`, in wire order. Keep it quick.
    async fn session_update(&self, session_id: String, update: Value);
    async fn permission(&self, request: PermissionRequest) -> PermissionReply;
    /// `elicitation/create`: the agent asks the user a question.
    async fn elicitation(&self, params: Value) -> ElicitationReply;
    fn closed(&self) {}
}

struct Dispatch(Arc<dyn ClientHandler>);

impl Incoming for Dispatch {
    fn notification(&self, method: String, params: Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let handler = self.0.clone();
        Box::pin(async move {
            if method == "session/update" {
                let session = params.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_owned();
                if let Some(update) = params.get("update").cloned() {
                    handler.session_update(session, update).await;
                }
            }
        })
    }

    fn request(&self, method: String, params: Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RpcError>> + Send>> {
        let handler = self.0.clone();
        Box::pin(async move {
            match method.as_str() {
                "session/request_permission" => {
                    Ok(handler.permission(PermissionRequest::parse(&params)).await.to_result())
                }
                "elicitation/create" => Ok(handler.elicitation(params).await.to_result()),
                other => Err(RpcError::new(CODE_METHOD_NOT_FOUND, format!("unsupported client method {other}"))),
            }
        })
    }

    fn closed(&self) {
        self.0.closed();
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigValue {
    pub value: String,
    pub name: String,
}

/// A `select` session option (model, reasoning effort, mode, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigOption {
    pub id: String,
    pub category: Option<String>,
    pub current: String,
    pub values: Vec<ConfigValue>,
}

/// What `session/new|load|resume|fork` returns.
#[derive(Debug, Clone)]
pub struct SessionSetup {
    pub session_id: String,
    pub current_mode: Option<String>,
    pub modes: Vec<String>,
    pub options: Vec<ConfigOption>,
    pub raw: Value,
}

impl SessionSetup {
    fn parse(session_id: Option<&str>, raw: Value) -> Result<Self, RpcError> {
        let id = raw
            .get("sessionId")
            .and_then(Value::as_str)
            .or(session_id)
            .ok_or_else(|| RpcError::new(super::rpc::CODE_INTERNAL, "the agent returned no session id"))?
            .to_owned();
        let modes = raw.pointer("/modes/availableModes").and_then(Value::as_array).map(|l| {
            l.iter().filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned)).collect()
        });
        let options = raw
            .get("configOptions")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(parse_option).collect())
            .unwrap_or_default();
        Ok(Self {
            session_id: id,
            current_mode: raw.pointer("/modes/currentModeId").and_then(Value::as_str).map(str::to_owned),
            modes: modes.unwrap_or_default(),
            options,
            raw,
        })
    }

    pub fn option(&self, id: &str) -> Option<&ConfigOption> {
        self.options.iter().find(|o| o.id == id)
    }
    pub fn has_mode(&self, mode: &str) -> bool {
        self.modes.iter().any(|m| m == mode)
    }
}

fn parse_option(v: &Value) -> Option<ConfigOption> {
    let current = v.get("currentValue").map(|c| match c {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })?;
    let mut values = Vec::new();
    let mut take = |item: &Value| {
        if let Some(value) = item.get("value").and_then(Value::as_str) {
            values.push(ConfigValue {
                value: value.to_owned(),
                name: item.get("name").and_then(Value::as_str).unwrap_or(value).to_owned(),
            });
        }
    };
    for item in v.get("options").and_then(Value::as_array).into_iter().flatten() {
        if let Some(group) = item.get("options").and_then(Value::as_array) {
            group.iter().for_each(&mut take);
        } else {
            take(item);
        }
    }
    Some(ConfigOption {
        id: v.get("id")?.as_str()?.to_owned(),
        category: v.get("category").and_then(Value::as_str).map(str::to_owned),
        current,
        values,
    })
}

/// Answer of `_session/steering` (an extension both adapters implement).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Merged into the running turn.
    Injected,
    /// The turn had already ended; nothing was consumed. Send a normal prompt.
    PromptRequired,
    StartedNewTurn,
}

/// One MCP server handed to a session (stdio only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpStdio {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl McpStdio {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "command": self.command,
            "args": self.args,
            "env": self.env.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Clone)]
pub struct AcpClient {
    rpc: Rpc,
    /// `_meta` put on every `session/new|load|resume|fork` (the Claude
    /// adapter reads its SDK options from it).
    session_meta: Option<Value>,
}

fn cwd_str(cwd: &Path) -> String {
    cwd.to_string_lossy().into_owned()
}

fn servers(list: &[McpStdio]) -> Value {
    Value::Array(list.iter().map(McpStdio::to_json).collect())
}

impl AcpClient {
    pub fn new<R, W>(reader: R, writer: W, handler: Arc<dyn ClientHandler>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self { rpc: Rpc::connect(reader, writer, Arc::new(Dispatch(handler))), session_meta: None }
    }

    /// Every session this client opens carries `meta` as its `_meta`.
    pub fn with_session_meta(mut self, meta: Option<Value>) -> Self {
        self.session_meta = meta;
        self
    }

    fn open_params(&self, mut params: Value, meta: Option<Value>) -> Value {
        if let Some(meta) = meta.or_else(|| self.session_meta.clone()) {
            params["_meta"] = meta;
        }
        params
    }

    pub fn rpc(&self) -> &Rpc {
        &self.rpc
    }

    pub fn is_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    /// `initialize`. No file or terminal hosting is offered; form questions are.
    pub async fn initialize(&self, timeout: Duration) -> Result<Value, RpcError> {
        self.rpc
            .request_timeout(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                        "elicitation": { "form": {} },
                    },
                    "clientInfo": { "name": "onehall", "title": "OneHall", "version": env!("CARGO_PKG_VERSION") },
                }),
                Some(timeout),
            )
            .await
    }

    pub async fn new_session(&self, cwd: &Path, mcp: &[McpStdio], meta: Option<Value>) -> Result<SessionSetup, RpcError> {
        let params = self.open_params(json!({ "cwd": cwd_str(cwd), "mcpServers": servers(mcp) }), meta);
        SessionSetup::parse(None, self.rpc.request("session/new", params).await?)
    }

    pub async fn load_session(&self, id: &str, cwd: &Path, mcp: &[McpStdio]) -> Result<SessionSetup, RpcError> {
        let params = self.open_params(json!({ "sessionId": id, "cwd": cwd_str(cwd), "mcpServers": servers(mcp) }), None);
        SessionSetup::parse(Some(id), self.rpc.request("session/load", params).await?)
    }

    pub async fn resume_session(&self, id: &str, cwd: &Path, mcp: &[McpStdio]) -> Result<SessionSetup, RpcError> {
        let params = self.open_params(json!({ "sessionId": id, "cwd": cwd_str(cwd), "mcpServers": servers(mcp) }), None);
        SessionSetup::parse(Some(id), self.rpc.request("session/resume", params).await?)
    }

    /// `session/fork`. The MCP servers must be passed again: codex-acp keeps
    /// none from the parent (compat: fork carries MCP).
    pub async fn fork_session(&self, id: &str, cwd: &Path, mcp: &[McpStdio]) -> Result<SessionSetup, RpcError> {
        let params = self.open_params(json!({ "sessionId": id, "cwd": cwd_str(cwd), "mcpServers": servers(mcp) }), None);
        SessionSetup::parse(None, self.rpc.request("session/fork", params).await?)
    }

    /// Send a prompt and wait for the turn to end.
    pub async fn prompt(&self, session: &str, text: &str, message_id: Option<&str>) -> Result<StopReason, RpcError> {
        let mut params = json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] });
        if let Some(id) = message_id {
            params["messageId"] = json!(id);
        }
        let reply = self.rpc.request("session/prompt", params).await?;
        Ok(StopReason::parse(reply.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn")))
    }

    /// `session/cancel` (a notification: the pending prompt still answers).
    pub fn cancel(&self, session: &str) {
        self.rpc.notify("session/cancel", json!({ "sessionId": session }));
    }

    pub async fn set_mode(&self, session: &str, mode: &str) -> Result<(), RpcError> {
        self.rpc.request("session/set_mode", json!({ "sessionId": session, "modeId": mode })).await.map(drop)
    }

    pub async fn set_option(&self, session: &str, id: &str, value: &str) -> Result<(), RpcError> {
        self.rpc
            .request("session/set_config_option", json!({ "sessionId": session, "configId": id, "value": value }))
            .await
            .map(drop)
    }

    /// `_session/steering`: add to the running turn, or learn that it ended.
    pub async fn steer(&self, session: &str, text: &str) -> Result<SteerOutcome, RpcError> {
        let reply = self
            .rpc
            .request(
                "_session/steering",
                json!({
                    "sessionId": session,
                    "prompt": [{ "type": "text", "text": text }],
                    "_meta": { "steering": { "idleBehavior": "promptRequired" } },
                }),
            )
            .await?;
        match reply.get("outcome").and_then(Value::as_str) {
            Some("injected") => Ok(SteerOutcome::Injected),
            Some("promptRequired") => Ok(SteerOutcome::PromptRequired),
            Some("startedNewTurn") => Ok(SteerOutcome::StartedNewTurn),
            other => Err(RpcError::new(super::rpc::CODE_INTERNAL, format!("unexpected steering outcome {other:?}"))),
        }
    }

    /// `_session/async_task/stop`: stop one background task. `false` when the
    /// adapter declined.
    pub async fn stop_async_task(&self, session: &str, task: &str) -> Result<bool, RpcError> {
        let reply = self
            .rpc
            .request("_session/async_task/stop", json!({ "sessionId": session, "asyncTaskId": task }))
            .await?;
        Ok(reply.get("stopped").and_then(Value::as_bool).unwrap_or(false))
    }
}
