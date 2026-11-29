//! One ACP session as the run layer sees it: state tracked from the update
//! stream, prompt de-duplication, follow-ups, cancel, and "when is the turn
//! over". The conversation loop of Codeg's `connection.rs`, reduced to the
//! parts a dispatched run needs.
//!
//! Locking: everything a decision depends on lives in one mutex
//! ([`Inner`]). In particular the prompt ledger (the last [`LEDGER`] message
//! ids) and the "a turn is running" flag are changed under the same lock
//! acquisition, so a re-sent prompt can never slip between "not recorded yet"
//! and "already running" (design 1.6 #4).
use crate::acp::{
    client::{ClientHandler, ElicitationReply, PermissionReply, PermissionRequest, SteerOutcome},
    rpc::RpcError,
    AcpClient, StopReason,
};
use crate::adapters::cli::AdapterKind;
use crate::codex_cancel::{CodexCancelledTools, TaskDelta};
use crate::compat::{follow_up_route, mcp_unserved_notice, FollowUp};
use crate::permissions;
use crate::turn_end::{FinishReason, HoldConfig, HoldDecision, Pending, TurnEndHold};
use async_trait::async_trait;
use onehall_core::permission::PermissionPolicy;
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// How many recent prompt ids are remembered for de-duplication.
pub const LEDGER: usize = 32;

/// Ignores everything; for tests of the transport.
pub struct NullHandler;

#[async_trait]
impl ClientHandler for NullHandler {
    async fn session_update(&self, _: String, _: Value) {}
    async fn permission(&self, _: PermissionRequest) -> PermissionReply {
        PermissionReply::Cancelled
    }
    async fn elicitation(&self, _: Value) -> ElicitationReply {
        ElicitationReply::Cancel
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// Something happened that needs no action (advances the cursor).
    Observed,
    /// A permission or question card appeared (`waiting`) or was answered.
    Waiting { key: String, waiting: bool },
    /// A card nobody can answer: the run ends as "waiting for the owner".
    NeedsOwner { reason: String },
    /// A problem report; `code` is stable.
    Error { code: String, message: String },
    /// The run is over (recorded by the driver with [`Session::record`]).
    Finished { outcome: Finish, body: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub seq: u64,
    pub kind: EventKind,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub kind: AdapterKind,
    pub policy: PermissionPolicy,
    pub hold: HoldConfig,
    /// How long a cancel may wait for the adapter's own answer.
    pub cancel_ack_timeout: Duration,
}

impl SessionConfig {
    pub fn new(kind: AdapterKind, policy: PermissionPolicy) -> Self {
        Self { kind, policy, hold: HoldConfig::from_env(), cancel_ack_timeout: Duration::from_secs(10) }
    }
}

#[derive(Default)]
struct Inner {
    turn_in_flight: bool,
    turns_completed: u64,
    /// Non-terminal tool calls.
    active_tools: BTreeMap<String, ()>,
    /// Non-terminal async tasks (background shells, monitors).
    tasks: BTreeMap<String, ()>,
    subagents: BTreeMap<String, ()>,
    open_permissions: usize,
    open_questions: usize,
    last_activity: Option<Instant>,
    codex_tools: CodexCancelledTools,
    cancel_requested: bool,
    ledger: VecDeque<String>,
    running: Option<String>,
    queued: VecDeque<String>,
    needs_owner: Option<String>,
    mcp_notice: Option<String>,
    /// Assistant text of the turn in progress.
    text: String,
    events: Vec<SessionEvent>,
}

impl Inner {
    fn push(&mut self, kind: EventKind) {
        let seq = self.events.last().map_or(1, |e| e.seq + 1);
        self.events.push(SessionEvent { seq, kind });
    }
}

pub struct Shared {
    inner: Mutex<Inner>,
    cfg: SessionConfig,
    client: OnceLock<AcpClient>,
    session_id: OnceLock<String>,
    cancel_signal: Notify,
}

fn terminal_state(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "stopped" | "killed" | "cancelled" | "canceled" | "done" | "error")
}

impl Shared {
    fn client(&self) -> Option<&AcpClient> {
        self.client.get()
    }

    fn session(&self) -> &str {
        self.session_id.get().map(String::as_str).unwrap_or_default()
    }

    /// Request cancel of the running turn (idempotent). Codex: the shells
    /// this turn started are stopped too, one task at a time by the
    /// adapter's own task id.
    pub fn cancel(self: &Arc<Self>) {
        {
            let mut s = self.inner.lock().unwrap();
            if !s.turn_in_flight {
                return;
            }
            if !s.cancel_requested {
                s.cancel_requested = true;
                if self.cfg.kind == AdapterKind::Codex {
                    s.codex_tools.cancel_turn();
                }
            }
        }
        if let Some(client) = self.client() {
            client.cancel(self.session());
        }
        self.cancel_signal.notify_one();
        self.pump_stops();
    }

    /// Stop every proven, cancellable Codex shell of a cancelled turn. Safe
    /// to call after every update: `take_stops` hands each task out once.
    fn pump_stops(self: &Arc<Self>) {
        if self.cfg.kind != AdapterKind::Codex {
            return;
        }
        let stops = self.inner.lock().unwrap().codex_tools.take_stops();
        for task in stops {
            let me = self.clone();
            tokio::spawn(async move {
                let Some(client) = me.client() else { return };
                // Publication and the stop request can cross: retry a
                // negative or missing answer, without widening the target.
                for attempt in 0..3 {
                    let answer = tokio::time::timeout(
                        Duration::from_secs(2),
                        client.stop_async_task(me.session(), &task),
                    )
                    .await;
                    if matches!(answer, Ok(Ok(true))) {
                        return;
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                me.inner.lock().unwrap().push(EventKind::Error {
                    code: "codex_cancel_cleanup_unconfirmed".into(),
                    message: format!("could not confirm that cancelled Codex task {task} stopped; it may still be running"),
                });
            });
        }
    }

    fn note_needs_owner(self: &Arc<Self>, reason: String) {
        let first = {
            let mut s = self.inner.lock().unwrap();
            let first = s.needs_owner.is_none();
            if first {
                s.needs_owner = Some(reason.clone());
                s.push(EventKind::NeedsOwner { reason });
            }
            first
        };
        if first {
            // Nobody will answer: stop waiting at once.
            self.cancel();
        }
    }
}

#[async_trait]
impl ClientHandler for Arc<Shared> {
    async fn session_update(&self, _session_id: String, update: Value) {
        if std::env::var_os("ONEHALL_TRACE_UPDATES").is_some() {
            // Diagnostic: what the adapter reports, one line each.
            let line = update.to_string();
            eprintln!("update: {}", line.chars().take(400).collect::<String>());
        }
        {
            let mut s = self.inner.lock().unwrap();
            s.last_activity = Some(Instant::now());
            let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or_default();
            let id = update.get("toolCallId").and_then(Value::as_str);
            match kind {
                "tool_call" | "tool_call_update" => {
                    if self.cfg.kind == AdapterKind::Codex {
                        s.codex_tools.observe_tool(&update);
                    }
                    // Claude reports a background shell only as the tool's
                    // result (`backgroundTaskId`); it has no spawn update and
                    // no end update, so it counts until the turn-end ceiling.
                    if let Some(bg) = update
                        .pointer("/_meta/claudeCode/toolResponse/backgroundTaskId")
                        .and_then(Value::as_str)
                    {
                        s.tasks.insert(format!("claude-bg:{bg}"), ());
                    }
                    if let Some(id) = id {
                        let status = update.get("status").and_then(Value::as_str).unwrap_or("in_progress");
                        if matches!(status, "completed" | "failed") {
                            s.active_tools.remove(id);
                        } else {
                            s.active_tools.insert(id.to_owned(), ());
                        }
                    }
                }
                "async_task_spawned" | "async_task_state_update" | "async_task_progress" => {
                    if let Some(delta) = TaskDelta::from_update(&update) {
                        if self.cfg.kind == AdapterKind::Codex {
                            s.codex_tools.observe_task(&delta);
                        }
                        let ended = delta.state.as_deref().is_some_and(terminal_state);
                        if ended {
                            s.tasks.remove(&delta.task_id);
                        } else {
                            s.tasks.insert(delta.task_id, ());
                        }
                    }
                }
                "subagent_spawned" | "subagent_state_update" => {
                    let who = update.get("subagentId").or_else(|| update.get("sessionId")).and_then(Value::as_str);
                    if let Some(who) = who {
                        let ended = update.get("state").and_then(Value::as_str).is_some_and(terminal_state);
                        if ended {
                            s.subagents.remove(who);
                        } else {
                            s.subagents.insert(who.to_owned(), ());
                        }
                    }
                }
                "agent_message_chunk" => {
                    if let Some(t) = update.pointer("/content/text").and_then(Value::as_str) {
                        s.text.push_str(t);
                    }
                }
                "notice" => {
                    if let Some(text) = mcp_unserved_notice(&update) {
                        s.mcp_notice = Some(text.clone());
                        s.push(EventKind::Error { code: "mcp_unserved".into(), message: text });
                    }
                }
                _ => {}
            }
            s.push(EventKind::Observed);
        }
        self.pump_stops();
    }

    async fn permission(&self, request: PermissionRequest) -> PermissionReply {
        let verdict = permissions::decide(self.cfg.policy, &request);
        let key = format!("permission:{}", request.tool_call_id.clone().unwrap_or_default());
        {
            let mut s = self.inner.lock().unwrap();
            s.last_activity = Some(Instant::now());
            if verdict.needs_owner.is_some() {
                s.push(EventKind::Waiting { key, waiting: true });
            }
        }
        if let Some(reason) = verdict.needs_owner {
            self.note_needs_owner(reason);
        }
        verdict.reply
    }

    async fn elicitation(&self, params: Value) -> ElicitationReply {
        let reason = permissions::question_reason(&params);
        {
            let mut s = self.inner.lock().unwrap();
            s.last_activity = Some(Instant::now());
            let key = format!("question:{}", s.events.len() + 1);
            s.push(EventKind::Waiting { key, waiting: true });
        }
        self.note_needs_owner(reason);
        ElicitationReply::Decline
    }
}

/// What came of handing a message to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// This message id was already seen: nothing was sent.
    Duplicate,
    /// A turn ran; how it ended.
    Turn(TurnResult),
    /// Merged into the running turn.
    Steered,
    /// Held until the running turn is over, then sent as a prompt.
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    pub stop: StopReasonLabel,
    pub finish: FinishLabel,
    /// Work still pending when the hold ceiling ended the run.
    pub left_pending: Option<String>,
    pub needs_owner: Option<String>,
    pub mcp_unserved: Option<String>,
    /// What the agent said in the turn.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopReasonLabel(pub StopReason);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishLabel {
    NoHold,
    Quiet,
    Ceiling,
}

#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
}

impl Session {
    pub fn new(cfg: SessionConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::new(Inner::default()),
                cfg,
                client: OnceLock::new(),
                session_id: OnceLock::new(),
                cancel_signal: Notify::new(),
            }),
        }
    }

    /// The handler to give [`AcpClient::new`].
    pub fn handler(&self) -> Arc<dyn ClientHandler> {
        Arc::new(self.shared.clone())
    }

    /// Bind the connected client and the opened session.
    pub fn attach(&self, client: AcpClient, session_id: String) {
        let _ = self.shared.client.set(client);
        let _ = self.shared.session_id.set(session_id);
    }

    pub fn session_id(&self) -> &str {
        self.shared.session()
    }

    pub fn cancel(&self) {
        self.shared.cancel();
    }

    pub fn turn_in_flight(&self) -> bool {
        self.shared.inner.lock().unwrap().turn_in_flight
    }
    pub fn turns_completed(&self) -> u64 {
        self.shared.inner.lock().unwrap().turns_completed
    }
    pub fn needs_owner(&self) -> Option<String> {
        self.shared.inner.lock().unwrap().needs_owner.clone()
    }
    pub fn events_after(&self, after: u64) -> Vec<SessionEvent> {
        self.shared.inner.lock().unwrap().events.iter().filter(|e| e.seq > after).cloned().collect()
    }
    /// Append an event of the driver's own (the end of the run).
    pub fn record(&self, kind: EventKind) -> u64 {
        let mut s = self.shared.inner.lock().unwrap();
        s.push(kind);
        s.events.last().map_or(0, |e| e.seq)
    }
    pub fn pending(&self) -> Pending {
        pending_of(&self.shared.inner.lock().unwrap())
    }

    /// Send one message. The id is recorded and the "running" state set in the
    /// same lock acquisition as the duplicate check.
    pub async fn send(&self, text: &str, message_id: &str) -> Result<SendOutcome, RpcError> {
        let shared = &self.shared;
        let first = {
            let mut s = shared.inner.lock().unwrap();
            if s.ledger.iter().any(|seen| seen == message_id) {
                return Ok(SendOutcome::Duplicate);
            }
            s.ledger.push_back(message_id.to_owned());
            while s.ledger.len() > LEDGER {
                s.ledger.pop_front();
            }
            let cards = s.open_permissions + s.open_questions;
            match follow_up_route(s.turn_in_flight, cards) {
                FollowUp::Prompt => {
                    s.turn_in_flight = true;
                    s.cancel_requested = false;
                    s.text.clear();
                    s.running = Some(message_id.to_owned());
                    if shared.cfg.kind == AdapterKind::Codex {
                        s.codex_tools.begin_turn();
                    }
                    FollowUp::Prompt
                }
                FollowUp::Queue => {
                    s.queued.push_back(text.to_owned());
                    return Ok(SendOutcome::Queued);
                }
                FollowUp::Steer => FollowUp::Steer,
            }
        };
        if first == FollowUp::Steer {
            let client = shared.client().ok_or_else(|| RpcError::closed("no connection"))?;
            return match client.steer(shared.session(), text).await? {
                SteerOutcome::Injected | SteerOutcome::StartedNewTurn => Ok(SendOutcome::Steered),
                // The turn ended first and nothing was consumed: a prompt.
                SteerOutcome::PromptRequired => {
                    {
                        let mut s = shared.inner.lock().unwrap();
                        s.ledger.retain(|id| id != message_id);
                    }
                    Box::pin(self.send(text, message_id)).await
                }
            };
        }
        let mut result = self.run_turn(text, message_id).await;
        // Messages queued behind a card run as turns of their own.
        while let Ok(done) = &result {
            let next = {
                let mut s = shared.inner.lock().unwrap();
                match s.queued.pop_front() {
                    Some(next) if done.needs_owner.is_none() => {
                        s.turn_in_flight = true;
                        s.cancel_requested = false;
                        s.text.clear();
                        if shared.cfg.kind == AdapterKind::Codex {
                            s.codex_tools.begin_turn();
                        }
                        Some(next)
                    }
                    _ => None,
                }
            };
            let Some(next) = next else { break };
            result = self.run_turn(&next, &format!("{message_id}:q")).await;
        }
        result.map(SendOutcome::Turn)
    }

    async fn run_turn(&self, text: &str, message_id: &str) -> Result<TurnResult, RpcError> {
        let shared = &self.shared;
        let client = shared.client().ok_or_else(|| RpcError::closed("no connection"))?.clone();
        let prompt = client.prompt(shared.session(), text, Some(message_id));
        tokio::pin!(prompt);
        let mut ack_deadline: Option<tokio::time::Instant> = None;
        let mut reported = false;
        let far = tokio::time::Instant::now() + Duration::from_secs(86_400);
        let answer = loop {
            tokio::select! {
                r = &mut prompt => break r,
                _ = shared.cancel_signal.notified() => {
                    ack_deadline.get_or_insert(tokio::time::Instant::now() + shared.cfg.cancel_ack_timeout);
                }
                _ = tokio::time::sleep_until(ack_deadline.unwrap_or(far)), if ack_deadline.is_some() && !reported => {
                    reported = true;
                    // The turn stays "in flight": no new prompt may overtake
                    // the acknowledgement.
                    shared.inner.lock().unwrap().push(EventKind::Error {
                        code: "codex_cancel_ack_timeout".into(),
                        message: "the adapter did not acknowledge the cancel in time".into(),
                    });
                }
            }
        };
        let answered_at = Instant::now();
        let (cancelled, needs_owner) = {
            let mut s = shared.inner.lock().unwrap();
            s.turn_in_flight = false;
            s.turns_completed += 1;
            s.last_activity = Some(answered_at);
            if shared.cfg.kind == AdapterKind::Codex {
                s.codex_tools.finish_turn();
            }
            (s.cancel_requested, s.needs_owner.clone())
        };
        let stop = match answer {
            Ok(stop) if cancelled => {
                let _ = stop;
                StopReason::Cancelled
            }
            Ok(stop) => stop,
            Err(e) if cancelled && e.is_closed() => StopReason::Cancelled,
            Err(e) => return Err(e),
        };
        shared.pump_stops();
        let holds = stop == StopReason::EndTurn && !cancelled && needs_owner.is_none();
        let hold = TurnEndHold::new(shared.cfg.hold, answered_at, holds);
        let (finish, left) = loop {
            let (last, pending) = {
                let s = shared.inner.lock().unwrap();
                (s.last_activity.unwrap_or(answered_at), pending_of(&s))
            };
            // A prompt sent while holding means the agent is busy again.
            match hold.decide(Instant::now(), last, pending) {
                HoldDecision::Wait(d) => tokio::time::sleep(d).await,
                HoldDecision::Finish(FinishReason::NoHold) => break (FinishLabel::NoHold, None),
                HoldDecision::Finish(FinishReason::Quiet) => break (FinishLabel::Quiet, None),
                HoldDecision::Finish(FinishReason::CeilingReached(p)) => break (FinishLabel::Ceiling, Some(p.describe())),
            }
        };
        let s = shared.inner.lock().unwrap();
        Ok(TurnResult {
            stop: StopReasonLabel(stop),
            finish,
            left_pending: left,
            needs_owner: s.needs_owner.clone(),
            mcp_unserved: s.mcp_notice.clone(),
            text: s.text.clone(),
        })
    }
}

fn pending_of(s: &Inner) -> Pending {
    Pending {
        permissions: s.open_permissions,
        questions: s.open_questions,
        tasks: s.tasks.len(),
        subagents: s.subagents.len(),
        // Tool calls of a turn the agent began itself (no prompt running).
        own_turn_tools: if s.turn_in_flight { 0 } else { s.active_tools.len() },
    }
}

#[cfg(test)]
mod tests;
