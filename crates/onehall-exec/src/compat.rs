//! Adapter compatibility points (design 7.3, from the v0.40 -> v0.48.1 review
//! section 3). Each is a small pure function so it can be tested alone; the
//! tests carry the point's keyword in their name (`compat_...`).
//!
//! Sources: Codeg v0.48.1 `acp/connection.rs` (`classify_session_load_error`,
//! `codex_session_has_active_writer`, `codex_thread_provider_refused`,
//! `claude_startup_failure_reason`, `build_steer_params`),
//! `acp/codex_model_catalog.rs` (strict enums), `acp/registry.rs`
//! (`approval_policy = "untrusted"` is refused by codex), and the shipped
//! adapter sources of claude-agent-acp 0.111.0 and codex-acp 2.11.0.
use crate::acp::{rpc::RpcError, AcpClient, SessionSetup};
use crate::adapters::cli::AdapterKind;
use crate::acp::client::McpStdio;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

// ---- 1. codex: `untrusted` approval policy no longer exists ----------------

/// codex refuses `approval_policy = "untrusted"` outright ("no longer
/// supported"). A tier never produces it; a member's own `CODEX_CONFIG` that
/// carries it has the key removed so the session can start.
pub fn strip_untrusted_approval(config: &mut Value) -> bool {
    match config {
        Value::Object(map) => {
            let mut removed = false;
            if map.get("approval_policy").and_then(Value::as_str) == Some("untrusted") {
                map.remove("approval_policy");
                removed = true;
            }
            for v in map.values_mut() {
                removed |= strip_untrusted_approval(v);
            }
            removed
        }
        Value::Array(list) => list.iter_mut().fold(false, |acc, v| strip_untrusted_approval(v) | acc),
        _ => false,
    }
}

// ---- 2. codex: a follow-up while a turn runs is steered ---------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUp {
    /// No turn is running: an ordinary prompt.
    Prompt,
    /// Merge into the running turn (`_session/steering`, `promptRequired`).
    Steer,
    /// A card is waiting: hold the message until the turn is over.
    Queue,
}

/// codex-acp 2.4.0 steers a message sent mid-turn into that turn; with an
/// approval card open it queues instead. claude-agent-acp supports the same
/// `_session/steering` since 0.65.0. A steer that answers `promptRequired`
/// (the turn ended first) consumed nothing and is resent as a prompt.
pub fn follow_up_route(turn_in_flight: bool, open_cards: usize) -> FollowUp {
    match (turn_in_flight, open_cards) {
        (false, _) => FollowUp::Prompt,
        (true, 0) => FollowUp::Steer,
        (true, _) => FollowUp::Queue,
    }
}

// ---- 3 & 6. opening an existing session ------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFailure {
    /// Another process holds the session (`thread_active_writer`,
    /// `session_held_by_background`). Nothing is lost; try again later.
    Busy,
    /// codex-acp: the thread was made under another model provider.
    ProviderMismatch,
    /// The session is gone; only this one may fall back to `session/new`.
    Gone,
    /// Sign in again.
    AuthRequired,
    /// The CLI refused to start for a reason of the machine
    /// (`startupFailureReason`, e.g. `proxy_invalid`).
    CannotStart(String),
    Other,
}

const GONE_MARKERS: [&str; 4] = ["not found", "no such session", "does not exist", "session expired"];

fn provider_refused(text: &str) -> bool {
    (text.contains("This chat uses ")
        && (text.contains(", but your current provider is ")
            || text.contains("which is no longer configured")
            || text.contains("but your organization requires")))
        || text.contains("This chat\u{2019}s model provider settings no longer match")
        || text.contains("Cannot change this thread's model provider from ")
}

pub fn classify_open_error(e: &RpcError) -> OpenFailure {
    let details = e.data_str("details").unwrap_or_default();
    let text = format!("{} {}", e.message, details);
    if e.reason() == Some("thread_active_writer") || text.contains("already has an active writer") {
        return OpenFailure::Busy;
    }
    if provider_refused(&text) {
        return OpenFailure::ProviderMismatch;
    }
    match e.startup_failure_reason() {
        Some("session_held_by_background") => return OpenFailure::Busy,
        Some("worktree_resume_refused" | "worktree_unverified") => return OpenFailure::Gone,
        Some(reason) if e.code != crate::acp::rpc::CODE_AUTH_REQUIRED => {
            return OpenFailure::CannotStart(reason.to_owned())
        }
        _ => {}
    }
    if e.code == crate::acp::rpc::CODE_AUTH_REQUIRED {
        return OpenFailure::AuthRequired;
    }
    let lower = text.to_ascii_lowercase();
    if GONE_MARKERS.iter().any(|m| lower.contains(m)) {
        return OpenFailure::Gone;
    }
    OpenFailure::Other
}

/// A startup refusal in words, with its reason. claude-agent-acp 0.100.0:
/// the message is the CLI's own sentence; the reason goes with it back to the
/// caller (and the HQ), so the owner sees why a member did not start.
pub fn startup_failure_text(e: &RpcError) -> String {
    match e.startup_failure_reason() {
        Some(reason) => format!("{} (startup failure: {reason})", e.message),
        None => e.message.clone(),
    }
}

#[derive(Debug, Clone, Copy)]
pub enum OpenKind {
    New,
    Resume,
    Load,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// codex still holds the session as its writer after the whole budget.
    #[error("the session is busy (held by another process); it was not replaced by a new one")]
    Busy,
    #[error("the session's model provider no longer matches; it was not replaced by an empty one")]
    ProviderMismatch,
    #[error("sign-in required: {0}")]
    AuthRequired(String),
    #[error("the agent cannot start: {0}")]
    CannotStart(String),
    #[error("{0}")]
    Failed(String),
}

/// Retry budget for a session another process still holds.
#[derive(Debug, Clone, Copy)]
pub struct BusyBudget {
    pub total: Duration,
    pub first_delay: Duration,
    pub max_delay: Duration,
}

impl Default for BusyBudget {
    fn default() -> Self {
        Self { total: Duration::from_secs(30), first_delay: Duration::from_millis(250), max_delay: Duration::from_secs(4) }
    }
}

/// Open a session. Rules:
/// * `thread_active_writer` is retried (delay doubles) within the budget; when
///   the budget runs out the result is [`OpenError::Busy`], never a new
///   session, so the history stays reachable.
/// * `provider_mismatch`, auth and startup failures never fall back to
///   `session/new`.
/// * Only a session that is `Gone` may be replaced, and only when
///   `replace_if_gone` is set; the caller learns of it (`replaced = true`).
pub async fn open_session(
    client: &AcpClient,
    kind: OpenKind,
    session_id: Option<&str>,
    cwd: &Path,
    mcp: &[McpStdio],
    replace_if_gone: bool,
    budget: BusyBudget,
) -> Result<(SessionSetup, bool), OpenError> {
    let started = tokio::time::Instant::now();
    let mut delay = budget.first_delay;
    loop {
        let attempt = match (kind, session_id) {
            (OpenKind::Resume, Some(id)) => client.resume_session(id, cwd, mcp).await,
            (OpenKind::Load, Some(id)) => client.load_session(id, cwd, mcp).await,
            _ => client.new_session(cwd, mcp, None).await,
        };
        let error = match attempt {
            Ok(setup) => return Ok((setup, false)),
            Err(e) => e,
        };
        match classify_open_error(&error) {
            OpenFailure::Busy => {
                if started.elapsed() + delay > budget.total {
                    return Err(OpenError::Busy);
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(budget.max_delay);
            }
            OpenFailure::ProviderMismatch => return Err(OpenError::ProviderMismatch),
            OpenFailure::AuthRequired => return Err(OpenError::AuthRequired(startup_failure_text(&error))),
            OpenFailure::CannotStart(_) => return Err(OpenError::CannotStart(startup_failure_text(&error))),
            OpenFailure::Gone if replace_if_gone => {
                return client
                    .new_session(cwd, mcp, None)
                    .await
                    .map(|s| (s, true))
                    .map_err(|e| OpenError::Failed(startup_failure_text(&e)));
            }
            OpenFailure::Gone | OpenFailure::Other => return Err(OpenError::Failed(startup_failure_text(&error))),
        }
    }
}

// ---- 4. codex 0.170+: strict config values ---------------------------------

const WEB_SEARCH_PROVIDERS: [&str; 2] = ["standalone", "search_mcp"];
const MODEL_MESSAGE_TEXT: [&str; 3] = ["persistent_instructions", "instructions_template", "content_filter_guidance"];

fn model_messages_ok(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(members) => MODEL_MESSAGE_TEXT
            .iter()
            .all(|f| members.get(*f).is_none_or(|v| v.is_null() || v.is_string())),
        _ => false,
    }
}

/// codex 0.170+ rejects a whole configuration on one bad enum or text value.
/// Drop `web_search_provider` unless it is `null` or a known variant, drop a
/// `model_messages` whose text members are not strings or `null`. Returns the
/// keys removed. Applies at any depth (model catalog entries nest them).
pub fn sanitize_codex_config(config: &mut Value) -> Vec<String> {
    let mut removed = Vec::new();
    fn walk(v: &mut Value, removed: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                if let Some(p) = map.get("web_search_provider") {
                    let ok = p.is_null() || p.as_str().is_some_and(|s| WEB_SEARCH_PROVIDERS.contains(&s));
                    if !ok {
                        map.remove("web_search_provider");
                        removed.push("web_search_provider".into());
                    }
                }
                if map.get("model_messages").is_some_and(|m| !model_messages_ok(m)) {
                    map.remove("model_messages");
                    removed.push("model_messages".into());
                }
                for child in map.values_mut() {
                    walk(child, removed);
                }
            }
            Value::Array(list) => list.iter_mut().for_each(|c| walk(c, removed)),
            _ => {}
        }
    }
    walk(config, &mut removed);
    if strip_untrusted_approval(config) {
        removed.push("approval_policy".into());
    }
    removed
}

// ---- 7. codex: no prompt suggestions on unattended runs -------------------

pub const CODEX_PROMPT_SUGGESTIONS_ENV: (&str, &str) = ("CODEX_ACP_PROMPT_SUGGESTIONS", "false");

/// Environment every unattended launch of `kind` carries.
pub fn adapter_env_defaults(kind: AdapterKind) -> Vec<(String, String)> {
    match kind {
        // A prediction of the next user line costs a model call per turn.
        AdapterKind::Codex => vec![(CODEX_PROMPT_SUGGESTIONS_ENV.0.into(), CODEX_PROMPT_SUGGESTIONS_ENV.1.into())],
        // Makes the CLI report why it refused to start (`startupFailureReason`).
        AdapterKind::Claude => vec![("CLAUDE_CODE_STARTUP_FAILURE_RESULTS".into(), "1".into())],
    }
}

// ---- 9. claude: Auto is the default mode since 0.101 -----------------------

/// A dispatched run names its mode. Auto lets Claude decide permissions
/// itself and can still raise cards; the tier's mode is set explicitly, and a
/// session that does not offer it is an error, not a silent fallback.
pub fn require_mode(setup: &SessionSetup, mode: &str) -> Result<bool, String> {
    if !setup.has_mode(mode) {
        return Err(format!("the agent offers no \"{mode}\" mode (offers: {})", setup.modes.join(", ")));
    }
    Ok(setup.current_mode.as_deref() != Some(mode))
}

// ---- 10. claude: managed policy may keep MCP servers out -------------------

/// claude-agent-acp 0.111.0 starts a session without its MCP servers when the
/// machine's managed settings (`disableSideloadFlags`) refuse them, and says so
/// in a `notice` update (`MCP server "x" failed to start` / `... managed
/// settings (disableSideloadFlags) ...`). Returns the notice text.
pub fn mcp_unserved_notice(update: &Value) -> Option<String> {
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("notice") {
        return None;
    }
    let text = update.to_string();
    let hit = text.contains("disableSideloadFlags")
        || (text.contains("MCP server") && text.contains("failed to start"))
        || (text.contains("MCP servers") && text.contains("failed to start"));
    hit.then(|| {
        let title = update.get("title").and_then(Value::as_str).unwrap_or("MCP server failed to start");
        let description = update.get("description").and_then(Value::as_str).unwrap_or_default();
        format!("{title}. {description}").trim().to_owned()
    })
}

// ---- 6 (design 1.6). team runs: only onehall-mcp ---------------------------

pub const TEAM_MCP_NAME: &str = "onehall";

/// A team run carries `onehall-mcp` and nothing else from the machine's
/// shared MCP list (`~/.codex`, `~/.claude`): keep it to the one server the
/// host injects. Also used for `session/fork`, where codex-acp keeps no MCP
/// servers of the parent.
pub fn team_mcp_servers(injected: &[McpStdio]) -> Vec<McpStdio> {
    injected.iter().filter(|s| s.name == TEAM_MCP_NAME).cloned().collect()
}

// ---- 7. the Codeg bridge is not for team runs -------------------------------

/// `onehall codeg register` makes Codeg write `onehall-mcp` into the agents'
/// shared config files (`~/.claude.json`, `~/.codex/config.toml`). A member
/// of a team run reads the same files, and must not get that server: it
/// would be a second way to dispatch, as "codeg", from inside a run. Each
/// engine has its own switch.
///
/// Claude (the adapter passes `_meta.claudeCode.options` to the SDK and
/// appends its own disallowed tools): deny every tool of the server.
pub fn claude_session_meta() -> Value {
    json!({"claudeCode": {"options": {"disallowedTools": [format!("mcp__{}", onehall_core::codeg::SERVER_ID)]}}})
}

/// Codex: set the server disabled in the session config. A `command` is
/// given because Codex refuses an entry without a transport, and this one is
/// applied whether or not the server is registered.
pub fn hide_codeg_bridge_codex(config: &mut Value) {
    if !config.is_object() {
        *config = json!({});
    }
    let servers = config.as_object_mut().expect("object").entry("mcp_servers").or_insert_with(|| json!({}));
    if !servers.is_object() {
        *servers = json!({});
    }
    servers[onehall_core::codeg::SERVER_ID] = json!({"command": "true", "enabled": false});
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn err(code: i64, message: &str, data: Value) -> RpcError {
        RpcError { code, message: message.into(), data: Some(data) }
    }

    #[test]
    fn compat_codex_untrusted_approval_policy_is_removed() {
        let mut cfg = json!({"approval_policy": "untrusted", "x": {"approval_policy": "untrusted"}, "ok": {"approval_policy": "never"}});
        assert!(strip_untrusted_approval(&mut cfg));
        assert_eq!(cfg, json!({"x": {}, "ok": {"approval_policy": "never"}}));
        // And the two tiers never name it.
        for tier in ["all", "workspace"] {
            let mode = onehall_core::members::launch::tier_mode("codex", tier).unwrap();
            assert_ne!(mode, "untrusted");
        }
    }

    #[test]
    fn compat_codex_prompt_required_steers_and_a_card_queues() {
        assert_eq!(follow_up_route(false, 0), FollowUp::Prompt);
        assert_eq!(follow_up_route(true, 0), FollowUp::Steer);
        assert_eq!(follow_up_route(true, 1), FollowUp::Queue);
    }

    #[test]
    fn compat_codex_provider_mismatch_is_classified_and_never_replaced() {
        let e = err(-32603, "Internal error", json!({"details": "failed to load configuration: Cannot change this thread's model provider from `a` to `b` on resume."}));
        assert_eq!(classify_open_error(&e), OpenFailure::ProviderMismatch);
        let e = err(-32603, "x", json!({"details": "This chat uses openai, but your current provider is other"}));
        assert_eq!(classify_open_error(&e), OpenFailure::ProviderMismatch);
    }

    #[tokio::test]
    async fn compat_codex_provider_mismatch_does_not_open_a_new_session() {
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (cw, ar) = duplex(8192);
        let (mut aw, cr) = duplex(8192);
        let news = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = news.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(ar).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let m: Value = serde_json::from_str(&line).unwrap();
                let reply = match m["method"].as_str().unwrap() {
                    "session/resume" => json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32603,"message":"Internal error","data":{"details":"Cannot change this thread's model provider from `a` to `b` on resume."}}}),
                    _ => { seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst); json!({"jsonrpc":"2.0","id":m["id"],"result":{"sessionId":"fresh"}}) }
                };
                aw.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let client = AcpClient::new(cr, cw, std::sync::Arc::new(crate::session::NullHandler));
        let r = open_session(&client, OpenKind::Resume, Some("old"), Path::new("/w"), &[], true, BusyBudget::default()).await;
        assert!(matches!(r, Err(OpenError::ProviderMismatch)), "{r:?}");
        assert_eq!(news.load(std::sync::atomic::Ordering::SeqCst), 0, "no empty session was created");
    }

    #[test]
    fn compat_codex_config_strict_enums_are_cleaned() {
        let mut cfg = json!({
            "web_search_provider": "bogus",
            "model_messages": {"content_filter_guidance": 42},
            "model_catalog": [{"slug": "a", "web_search_provider": "standalone", "model_messages": {"persistent_instructions": "hi"}},
                              {"slug": "b", "web_search_provider": null}],
        });
        let removed = sanitize_codex_config(&mut cfg);
        assert_eq!(removed, vec!["web_search_provider", "model_messages"]);
        assert!(cfg.get("web_search_provider").is_none());
        assert!(cfg.get("model_messages").is_none());
        assert_eq!(cfg["model_catalog"][0]["web_search_provider"], "standalone");
        assert!(cfg["model_catalog"][1]["web_search_provider"].is_null());
    }

    #[test]
    fn compat_codeg_bridge_is_hidden_from_both_engines() {
        let meta = claude_session_meta();
        assert_eq!(meta["claudeCode"]["options"]["disallowedTools"], json!(["mcp__onehall-codeg"]));
        let mut cfg = json!({"model": "m", "mcp_servers": {"keep": {"command": "x"}, "onehall-codeg": {"command": "onehall-mcp", "enabled": true}}});
        hide_codeg_bridge_codex(&mut cfg);
        assert_eq!(cfg["mcp_servers"]["onehall-codeg"], json!({"command": "true", "enabled": false}));
        assert_eq!(cfg["mcp_servers"]["keep"], json!({"command": "x"}), "other servers are left alone");
        assert_eq!(cfg["model"], "m");
        let mut empty = Value::Null;
        hide_codeg_bridge_codex(&mut empty);
        assert_eq!(empty["mcp_servers"]["onehall-codeg"]["enabled"], false);
    }

    #[test]
    fn compat_codex_fork_carries_only_the_team_mcp() {
        let injected = [
            McpStdio { name: "onehall".into(), command: "onehall-mcp".into(), args: vec![], env: vec![] },
            McpStdio { name: "playwright".into(), command: "x".into(), args: vec![], env: vec![] },
        ];
        let kept = team_mcp_servers(&injected);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "onehall");
        assert!(team_mcp_servers(&[]).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn compat_codex_thread_active_writer_retries_within_budget_then_reports_busy() {
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (cw, ar) = duplex(8192);
        let (mut aw, cr) = duplex(8192);
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = tries.clone();
        let free_after = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3));
        let gate = free_after.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(ar).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let m: Value = serde_json::from_str(&line).unwrap();
                let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let reply = if n > gate.load(std::sync::atomic::Ordering::SeqCst) {
                    json!({"jsonrpc":"2.0","id":m["id"],"result":{"sessionId":"old"}})
                } else {
                    json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32600,"message":"Invalid request: This Codex session is in use by another Codex client","data":{"reason":"thread_active_writer"}}})
                };
                aw.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let client = AcpClient::new(cr, cw, std::sync::Arc::new(crate::session::NullHandler));
        let (setup, replaced) = open_session(&client, OpenKind::Load, Some("old"), Path::new("/w"), &[], true, BusyBudget::default()).await.unwrap();
        assert_eq!(setup.session_id, "old");
        assert!(!replaced);
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 4);

        // A holder that never lets go: busy, and no session/new was sent.
        free_after.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        let short = BusyBudget { total: Duration::from_secs(2), ..BusyBudget::default() };
        let r = open_session(&client, OpenKind::Load, Some("old"), Path::new("/w"), &[], true, short).await;
        assert!(matches!(r, Err(OpenError::Busy)), "{r:?}");
    }

    #[test]
    fn compat_claude_startup_failure_reason_is_passed_back() {
        let e = err(-32603, "Invalid proxy URL in HTTPS_PROXY", json!({"startupFailureReason": "proxy_invalid"}));
        assert_eq!(classify_open_error(&e), OpenFailure::CannotStart("proxy_invalid".into()));
        assert_eq!(startup_failure_text(&e), "Invalid proxy URL in HTTPS_PROXY (startup failure: proxy_invalid)");
        let auth = err(crate::acp::rpc::CODE_AUTH_REQUIRED, "sign in", json!({"startupFailureReason": "gateway_signin_required"}));
        assert_eq!(classify_open_error(&auth), OpenFailure::AuthRequired);
        let held = err(-32603, "held", json!({"startupFailureReason": "session_held_by_background"}));
        assert_eq!(classify_open_error(&held), OpenFailure::Busy);
    }

    #[test]
    fn compat_claude_auto_mode_is_replaced_by_the_tier_mode_or_fails() {
        let setup = SessionSetup {
            session_id: "s".into(),
            current_mode: Some("auto".into()),
            modes: vec!["default".into(), "auto".into(), "bypassPermissions".into()],
            options: vec![],
            raw: json!({}),
        };
        assert_eq!(require_mode(&setup, "bypassPermissions"), Ok(true), "Auto is the default; the mode must be set");
        assert_eq!(require_mode(&setup, "auto"), Ok(false));
        assert!(require_mode(&setup, "agent-full-access").unwrap_err().contains("offers no"));
    }

    #[test]
    fn compat_claude_sideload_flags_notice_is_detected() {
        let notice = json!({"sessionUpdate": "notice", "severity": "warning",
            "title": "MCP server \"onehall\" failed to start",
            "description": "Its tools are unavailable in this session. Your organization's managed settings (disableSideloadFlags) let Claude Code use MCP servers only from sources that your administrator approved."});
        assert!(mcp_unserved_notice(&notice).unwrap().contains("onehall"));
        assert!(mcp_unserved_notice(&json!({"sessionUpdate": "plan"})).is_none());
        assert!(mcp_unserved_notice(&json!({"sessionUpdate": "notice", "title": "Model fallback"})).is_none());
    }

    #[test]
    fn compat_prompt_suggestions_are_off_for_codex_runs() {
        let env = adapter_env_defaults(AdapterKind::Codex);
        assert!(env.contains(&("CODEX_ACP_PROMPT_SUGGESTIONS".into(), "false".into())));
        let env = adapter_env_defaults(AdapterKind::Claude);
        assert!(env.iter().any(|(k, _)| k == "CLAUDE_CODE_STARTUP_FAILURE_RESULTS"));
    }
}
