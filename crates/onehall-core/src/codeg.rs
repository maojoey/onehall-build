//! The bridge to a stock Codeg: register `onehall-mcp` as an MCP server that
//! Codeg's own Claude and Codex agents can use, through Codeg's HTTP API
//! (`mcp_upsert_local_server`, `mcp_set_server_apps`, `mcp_remove_server`,
//! `mcp_scan_local`; checked against v0.48.1).
//!
//! Codeg writes the server into each agent's real config file
//! (`~/.claude.json`, `~/.codex/config.toml`), so a OneHall team run, which
//! shares those files, would see it too. The launch layer hides it from
//! members (`onehall-exec`: `compat::hide_codeg_bridge`), using [`SERVER_ID`].
//!
//! The Codeg-side caller is one fixed identity, [`ORIGIN`]. Its token is a
//! file in the data directory, not a per-run token: it lives as long as the
//! registration. It can only use `/mcp-api`, never the owner API.
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

/// The server's id in Codeg, and therefore its name inside the agents. It is
/// not `onehall`: that name belongs to the server a OneHall run is given.
pub const SERVER_ID: &str = "onehall-codeg";
/// Who a request from Codeg is, for grants, audit and "your own requests".
pub const ORIGIN: &str = "codeg";
/// Selects the Codeg tool list in `onehall-mcp` (no `hall_reply`).
pub const MODE_ENV: &str = "ONEHALL_MCP_MODE";
pub const MODE_CODEG: &str = "codeg";
/// Codeg's wire names of the agents that get the server.
pub const APPS: [&str; 2] = ["claude_code", "codex"];
const TOKEN_FILE: &str = "codeg-bridge-token";

/// The bridge token: read from the data directory, created (owner-only) when
/// missing. The server and the `onehall codeg` command both call this.
pub fn bridge_token(data_dir: &Path) -> std::io::Result<String> {
    let file = data_dir.join(TOKEN_FILE);
    if let Ok(t) = std::fs::read_to_string(&file) {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_owned());
        }
    }
    std::fs::create_dir_all(data_dir)?;
    let t = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    std::fs::write(&file, &t)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(t)
}

/// The current bridge token, if one exists. The server asks on every call, so
/// removing it ([`revoke_bridge_token`]) takes effect without a restart.
pub fn read_bridge_token(data_dir: &Path) -> Option<String> {
    let t = std::fs::read_to_string(data_dir.join(TOKEN_FILE)).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// Delete the token: whatever still holds it is refused from now on.
pub fn revoke_bridge_token(data_dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(data_dir.join(TOKEN_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What Codeg is told to run.
pub fn spec(mcp_bin: &Path, onehall_url: &str, token: &str) -> Value {
    json!({
        "type": "stdio",
        "command": mcp_bin.to_string_lossy(),
        "args": [],
        "env": {
            "ONEHALL_MCP_URL": onehall_url.trim_end_matches('/'),
            "ONEHALL_MCP_TOKEN": token,
            MODE_ENV: MODE_CODEG,
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    /// Codeg has no such server.
    NotRegistered,
    /// Same command, URL and token, on exactly Claude Code and Codex.
    Registered { apps: Vec<String> },
    /// Something is there but not what `register` would write.
    Different { apps: Vec<String>, why: String },
}

/// Compare what a Codeg scan reports with what `register` would write.
/// `scan` is the answer of `mcp_scan_local`. Token values are compared but
/// never reported.
pub fn classify(scan: &Value, expected: &Value) -> State {
    let Some(found) = scan["servers"].as_array().and_then(|l| l.iter().find(|s| s["id"] == SERVER_ID)) else {
        return State::NotRegistered;
    };
    let mut apps: Vec<String> = found["apps"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    apps.sort();
    let mut want: Vec<String> = APPS.iter().map(|a| (*a).to_owned()).collect();
    want.sort();
    let spec = &found["spec"];
    let why = if spec["command"] != expected["command"] {
        Some("another command")
    } else if spec["env"] != expected["env"] {
        Some("another address, token or mode")
    } else if spec["args"].as_array().is_some_and(|a| !a.is_empty()) {
        Some("extra arguments")
    } else if apps != want {
        Some("not exactly on Claude Code and Codex")
    } else {
        None
    };
    match why {
        None => State::Registered { apps },
        Some(w) => State::Different { apps, why: w.to_owned() },
    }
}

/// Where a OneHall run's agent session can be opened in Codeg.
///
/// The key is the agent's own session id (`hall_task_runtime.external_session_id`,
/// the file stem of the Claude session file, the Codex thread id): the same
/// id Codeg's parsers report as a conversation's `external_id`, because both
/// read the agents' shared `~/.claude` and `~/.codex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLink {
    /// `codeg://session/<id>`, for a Codeg desktop on the viewer's machine.
    pub deep_link: Option<String>,
    /// A path of the Codeg web UI (`/workspace?folderId=..&conversationId=..&agent=..`).
    pub web_path: Option<String>,
    /// `ready`, `not_configured`, `unknown_session`, `unreachable`, `unsupported_agent`, `bad_session_id`.
    pub state: &'static str,
    pub reason: String,
}

fn link(state: &'static str, reason: impl Into<String>) -> SessionLink {
    SessionLink { deep_link: None, web_path: None, state, reason: reason.into() }
}

/// Only plain ids are put into a URL; an agent's ids are UUID-like.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The answer when this hall has no Codeg configured: the desktop link is
/// still fine, a Codeg desktop on the viewer's machine has its own database.
pub fn no_codeg_link(agent: &str, session_id: &str) -> SessionLink {
    if !APPS.contains(&agent) {
        return link("unsupported_agent", format!("{agent} sessions are not opened in Codeg"));
    }
    if !valid_session_id(session_id) {
        return link("bad_session_id", "the session id is not a plain id");
    }
    SessionLink {
        deep_link: Some(format!("codeg://session/{session_id}")),
        web_path: None,
        state: "not_configured",
        reason: "this hall has no Codeg web server configured (--codeg-url)".into(),
    }
}

fn ready_link(agent: &str, session: &str, folder: i64, conversation: i64) -> SessionLink {
    SessionLink {
        deep_link: Some(format!("codeg://session/{session}")),
        web_path: Some(format!("/workspace?folderId={folder}&conversationId={conversation}&agent={agent}")),
        state: "ready",
        reason: String::new(),
    }
}

/// A Codeg conversation row of this session, if there is one.
fn find_row(rows: &Value, agent: &str, session: &str) -> Option<(i64, i64)> {
    rows.as_array()?.iter().find(|r| r["agent_type"] == agent && r["external_id"] == session).and_then(|r| Some((r["folder_id"].as_i64()?, r["id"].as_i64()?)))
}

/// Codeg's HTTP API: `POST {base}/api/<command>`, JSON, `Authorization: Bearer`.
pub struct Codeg {
    base: String,
    token: String,
    http: reqwest::Client,
}

impl Codeg {
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build().unwrap_or_default(),
        }
    }

    pub async fn call(&self, command: &str, body: Value) -> Result<Value, String> {
        self.call_with_timeout(command, body, std::time::Duration::from_secs(60)).await
    }

    pub async fn call_with_timeout(&self, command: &str, body: Value, timeout: std::time::Duration) -> Result<Value, String> {
        let res = self
            .http
            .post(format!("{}/api/{command}", self.base))
            .timeout(timeout)
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Codeg is not reachable at {}: {e}", self.base))?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if status.as_u16() == 401 {
            return Err("Codeg refused the token".into());
        }
        if !status.is_success() {
            let cut: String = text.chars().take(400).collect();
            return Err(format!("Codeg {command}: {status}: {cut}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("Codeg {command}: unreadable answer: {e}"))
    }

    /// A sender receipt records an external ID but can lack an engine. Only
    /// link a unique, already indexed conversation on the originating hall.
    pub async fn origin_session_link(&self, session: &str) -> SessionLink {
        if !valid_session_id(session) {
            return link("bad_session_id", "invalid session id");
        }
        let rows = match self.call("list_all_conversations", json!({"includeChildren": true})).await {
            Ok(rows) => rows,
            Err(e) => return link("unreachable", e),
        };
        let Some(rows) = rows.as_array() else { return link("unreachable", "invalid conversation list"); };
        let mut matches = rows.iter().filter(|row| row["external_id"] == session);
        let Some(row) = matches.next() else { return link("unknown_session", "session not indexed"); };
        if matches.next().is_some() { return link("unknown_session", "ambiguous session id"); }
        match (row["agent_type"].as_str(), row["folder_id"].as_i64(), row["id"].as_i64()) {
            (Some(agent), Some(folder), Some(id)) if APPS.contains(&agent) => ready_link(agent, session, folder, id),
            _ => link("unknown_session", "session has no supported conversation"),
        }
    }

    /// Find the Codeg conversation of an agent session, asking Codeg to
    /// import the session first when Codeg has no row for it (its parsers
    /// read the session files; the import only adds a row, and the folder of
    /// the session's directory if Codeg has none).
    pub async fn session_link(&self, agent: &str, session_id: &str) -> SessionLink {
        if !APPS.contains(&agent) {
            return link("unsupported_agent", format!("{agent} sessions are not opened in Codeg"));
        }
        if !valid_session_id(session_id) {
            return link("bad_session_id", "the session id is not a plain id");
        }
        let deep_link = Some(format!("codeg://session/{session_id}"));
        let found = async {
            let rows = self.call("list_all_conversations", json!({})).await?;
            if let Some(hit) = find_row(&rows, agent, session_id) {
                return Ok::<_, String>(Some(hit));
            }
            let done = self.call("import_selected_sessions", json!({"selections": [{"agentType": agent, "externalId": session_id}]})).await?;
            if done["imported"].as_u64().unwrap_or(0) + done["restored"].as_u64().unwrap_or(0) == 0 {
                return Ok(None);
            }
            let rows = self.call("list_all_conversations", json!({})).await?;
            Ok(find_row(&rows, agent, session_id))
        }
        .await;
        match found {
            Ok(Some((folder, conversation))) => ready_link(agent, session_id, folder, conversation),
            Ok(None) => SessionLink {
                deep_link: None,
                web_path: None,
                state: "unknown_session",
                reason: "Codeg does not see this session (its folder or the agent's config directory differs)".into(),
            },
            Err(e) => SessionLink { deep_link, web_path: None, state: "unreachable", reason: e },
        }
    }

    pub async fn status(&self, expected: &Value) -> Result<State, String> {
        let scan = self.call("mcp_scan_local", json!({})).await?;
        Ok(classify(&scan, expected))
    }

    /// Idempotent. Writes nothing when the server is already as wanted.
    /// Returns the state found before and the state after.
    pub async fn register(&self, expected: &Value) -> Result<(State, State), String> {
        let before = self.status(expected).await?;
        if matches!(before, State::Registered { .. }) {
            return Ok((before.clone(), before));
        }
        self.call("mcp_upsert_local_server", json!({"serverId": SERVER_ID, "spec": expected, "apps": APPS})).await?;
        self.call("mcp_set_server_apps", json!({"serverId": SERVER_ID, "apps": APPS})).await?;
        let after = self.status(expected).await?;
        if !matches!(after, State::Registered { .. }) {
            return Err(format!("Codeg accepted the server but a scan shows {after:?}"));
        }
        Ok((before, after))
    }

    /// Removes the server from every agent. `false` when it was not there.
    pub async fn unregister(&self) -> Result<bool, String> {
        let removed = self.call("mcp_remove_server", json!({"serverId": SERVER_ID, "apps": null})).await?;
        Ok(removed.as_bool().unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State as St, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    fn expected() -> Value {
        spec(Path::new("/bin/onehall-mcp"), "http://127.0.0.1:47100/", "tok")
    }

    #[test]
    fn the_token_is_created_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let a = bridge_token(dir.path()).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(bridge_token(dir.path()).unwrap(), a);
        assert_eq!(read_bridge_token(dir.path()).as_deref(), Some(a.as_str()));
        revoke_bridge_token(dir.path()).unwrap();
        revoke_bridge_token(dir.path()).unwrap();
        assert!(read_bridge_token(dir.path()).is_none());
        let b = bridge_token(dir.path()).unwrap();
        assert_ne!(a, b, "a new token after a revoke");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(TOKEN_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "owner-only");
        }
    }

    #[test]
    fn the_spec_carries_the_address_token_and_codeg_mode() {
        let s = expected();
        assert_eq!(s["env"]["ONEHALL_MCP_URL"], "http://127.0.0.1:47100");
        assert_eq!(s["env"]["ONEHALL_MCP_TOKEN"], "tok");
        assert_eq!(s["env"][MODE_ENV], MODE_CODEG);
        assert_eq!(s["type"], "stdio");
    }

    #[test]
    fn classify_tells_absent_same_and_different_apart() {
        let want = expected();
        let mk = |spec: &Value, apps: Value| json!({"servers": [{"id": SERVER_ID, "spec": spec, "apps": apps}], "warnings": []});
        assert_eq!(classify(&json!({"servers": [{"id": "other", "spec": {}, "apps": []}]}), &want), State::NotRegistered);
        assert!(matches!(classify(&mk(&want, json!(["codex", "claude_code"])), &want), State::Registered { .. }));
        assert!(matches!(classify(&mk(&want, json!(["codex"])), &want), State::Different { .. }));
        let mut moved = want.clone();
        moved["env"]["ONEHALL_MCP_URL"] = json!("http://127.0.0.1:1");
        assert!(matches!(classify(&mk(&moved, json!(["claude_code", "codex"])), &want), State::Different { .. }));
        let mut other = want.clone();
        other["command"] = json!("/x");
        assert!(matches!(classify(&mk(&other, json!(["claude_code", "codex"])), &want), State::Different { .. }));
    }

    type Stored = Arc<Mutex<Option<(Value, Vec<String>)>>>;

    /// A stand-in for Codeg's four commands, remembering what it was asked.
    #[derive(Clone, Default)]
    struct Fake {
        server: Stored,
        writes: Arc<Mutex<Vec<String>>>,
        /// Conversation rows Codeg already has, and session ids its parsers see.
        conversations: Arc<Mutex<Vec<Value>>>,
        sessions: Arc<Mutex<Vec<String>>>,
    }

    async fn fake(
        St(f): St<Fake>,
        axum::extract::Path(cmd): axum::extract::Path<String>,
        headers: axum::http::HeaderMap,
        Json(body): Json<Value>,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer codeg-token") {
            return Err(axum::http::StatusCode::UNAUTHORIZED);
        }
        let apps = |b: &Value| b["apps"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
        match cmd.as_str() {
            "mcp_scan_local" => {
                let s = f.server.lock().unwrap().clone();
                let servers: Vec<Value> = s.into_iter().map(|(spec, apps)| json!({"id": SERVER_ID, "spec": spec, "apps": apps})).collect();
                Ok(Json(json!({"servers": servers, "warnings": []})))
            }
            "mcp_upsert_local_server" => {
                f.writes.lock().unwrap().push(cmd);
                *f.server.lock().unwrap() = Some((body["spec"].clone(), apps(&body)));
                Ok(Json(json!({})))
            }
            "mcp_set_server_apps" => {
                f.writes.lock().unwrap().push(cmd);
                if let Some(s) = f.server.lock().unwrap().as_mut() {
                    s.1 = apps(&body);
                }
                Ok(Json(json!({})))
            }
            "list_all_conversations" => {
                let rows = f.conversations.lock().unwrap().clone();
                Ok(Json(json!(rows)))
            }
            "import_selected_sessions" => {
                f.writes.lock().unwrap().push(cmd);
                let key = &body["selections"][0];
                let known = f.sessions.lock().unwrap().contains(&key["externalId"].as_str().unwrap_or("").to_owned());
                if known {
                    f.conversations.lock().unwrap().push(json!({"id": 7, "folder_id": 3, "agent_type": key["agentType"], "external_id": key["externalId"]}));
                }
                Ok(Json(json!({"imported": u32::from(known), "restored": 0})))
            }
            "mcp_remove_server" => {
                f.writes.lock().unwrap().push(cmd);
                Ok(Json(json!(f.server.lock().unwrap().take().is_some())))
            }
            _ => Err(axum::http::StatusCode::NOT_FOUND),
        }
    }

    async fn serve() -> (String, Fake) {
        let f = Fake::default();
        let app = Router::new().route("/api/{cmd}", post(fake)).with_state(f.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, f)
    }

    #[tokio::test]
    async fn register_is_idempotent_and_unregister_removes() {
        let (url, fake) = serve().await;
        let codeg = Codeg::new(&url, "codeg-token");
        let want = expected();
        assert_eq!(codeg.status(&want).await.unwrap(), State::NotRegistered);
        let (before, after) = codeg.register(&want).await.unwrap();
        assert_eq!(before, State::NotRegistered);
        assert!(matches!(after, State::Registered { .. }));
        assert_eq!(fake.writes.lock().unwrap().as_slice(), ["mcp_upsert_local_server", "mcp_set_server_apps"]);
        // Again: nothing is written.
        let (before, _) = codeg.register(&want).await.unwrap();
        assert!(matches!(before, State::Registered { .. }));
        assert_eq!(fake.writes.lock().unwrap().len(), 2);
        // A moved address is repaired.
        let moved = spec(Path::new("/bin/onehall-mcp"), "http://127.0.0.1:9", "tok");
        let (before, _) = codeg.register(&moved).await.unwrap();
        assert!(matches!(before, State::Different { .. }));
        assert!(codeg.unregister().await.unwrap());
        assert!(!codeg.unregister().await.unwrap());
        assert_eq!(codeg.status(&want).await.unwrap(), State::NotRegistered);
    }

    #[tokio::test]
    async fn a_session_is_linked_by_its_own_id_and_imported_once_when_codeg_has_no_row() {
        let (url, fake) = serve().await;
        fake.sessions.lock().unwrap().push("11111111-aaaa".into());
        let codeg = Codeg::new(&url, "codeg-token");
        let first = codeg.session_link("claude_code", "11111111-aaaa").await;
        assert_eq!(first.state, "ready", "{first:?}");
        assert_eq!(first.deep_link.as_deref(), Some("codeg://session/11111111-aaaa"));
        assert_eq!(first.web_path.as_deref(), Some("/workspace?folderId=3&conversationId=7&agent=claude_code"));
        assert_eq!(fake.writes.lock().unwrap().len(), 1, "one import");
        assert_eq!(codeg.origin_session_link("11111111-aaaa").await, first);
        assert_eq!(codeg.origin_session_link("missing").await.state, "unknown_session");
        // The row is there now: no second import.
        assert_eq!(codeg.session_link("claude_code", "11111111-aaaa").await.state, "ready");
        assert_eq!(fake.writes.lock().unwrap().len(), 1);
        fake.conversations.lock().unwrap().push(json!({"id": 8, "folder_id": 4, "agent_type": "codex", "external_id": "11111111-aaaa"}));
        assert_eq!(codeg.origin_session_link("11111111-aaaa").await.state, "unknown_session");
        assert_eq!(fake.writes.lock().unwrap().len(), 1);
        // A session Codeg's parsers do not see, a bad id, another agent.
        assert_eq!(codeg.session_link("codex", "zzzz").await.state, "unknown_session");
        assert_eq!(codeg.session_link("codex", "../x").await.state, "bad_session_id");
        assert_eq!(codeg.session_link("gemini", "a").await.state, "unsupported_agent");
        // Codeg down: the desktop link still works.
        let down = Codeg::new("http://127.0.0.1:1", "x").session_link("codex", "abc").await;
        assert_eq!((down.state, down.deep_link.as_deref()), ("unreachable", Some("codeg://session/abc")));
    }

    #[tokio::test]
    async fn a_wrong_codeg_token_and_a_dead_codeg_are_plain_errors() {
        let (url, _) = serve().await;
        let err = Codeg::new(&url, "nope").status(&expected()).await.unwrap_err();
        assert!(err.contains("refused the token"), "{err}");
        let err = Codeg::new("http://127.0.0.1:1", "x").status(&expected()).await.unwrap_err();
        assert!(err.contains("not reachable"), "{err}");
    }
}
