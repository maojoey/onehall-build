//! Starting one agent: the adapter process inside the run's process group,
//! the member's environment and tier mode injected at launch, the ACP
//! handshake, and the session opened and put in the tier's mode.
//!
//! What a launch injects (design 1.6 #2):
//! * the member environment (`launch_env` of onehall-core: the role manual as
//!   `CODEX_CONFIG`, the member's own read-only OneDesk key);
//! * the tier environment (`ONEHALL_HOST_TOOLS=agent` for the workspace tier),
//!   which this module consumes: it never reaches the agent;
//! * adapter defaults (`adapter_env_defaults`);
//! * the tier's ACP mode, named explicitly and required to exist;
//! * MCP: only the servers [`LaunchSpec::mcp`] lists, cut down to the team
//!   server by `team_mcp_servers`. This is the injection point for
//!   onehall-mcp (P4): fill `mcp` with its stdio command.
//!
//! Not covered: the machine's shared `~/.codex/skills`. Codex reads them from
//! its own home, and filtering them would mean pointing `CODEX_HOME` at a
//! copy; that is left to the owner's decision (see the P3 handoff).
use crate::acp::client::McpStdio;
use crate::acp::{AcpClient, SessionSetup};
use crate::adapters::cli::{installed_adapter, AdapterKind};
use crate::adapters::probe::adapter_command;
use crate::compat::{
    adapter_env_defaults, claude_session_meta, hide_codeg_bridge_codex, open_session, require_mode, sanitize_codex_config, team_mcp_servers,
    BusyBudget, OpenError, OpenKind,
};
use crate::process::{find_in_path, NativeGroup};
use crate::session::{Session, SessionConfig};
use onehall_core::members::launch::{merge_into, CODEX_CONFIG, HOST_TOOLS_ENV};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

pub struct LaunchSpec {
    pub kind: AdapterKind,
    /// The managed adapter root (`adapters::store::default_root`).
    pub adapters_root: PathBuf,
    pub cwd: PathBuf,
    /// From `members::launch::launch_env`.
    pub member_env: BTreeMap<String, String>,
    /// `TierLaunch::env`.
    pub tier_env: BTreeMap<String, String>,
    /// `TierLaunch::mode`.
    pub mode: String,
    pub session: SessionConfig,
    pub open: OpenKind,
    /// The agent session to load, resume or fork from.
    pub resume_id: Option<String>,
    pub mcp: Vec<McpStdio>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub handshake_timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("the {0} adapter is not installed; run `onehall adapters install`")]
    NotInstalled(&'static str),
    #[error("node was not found on PATH")]
    NoNode,
    #[error("cannot start the adapter: {0}")]
    Spawn(String),
    #[error("the agent did not answer the handshake: {0}")]
    Handshake(String),
    #[error(transparent)]
    Open(#[from] OpenError),
    #[error("{0}")]
    Mode(String),
}

/// The environment a launch changes: what to set and what to remove.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EnvPlan {
    pub set: BTreeMap<String, String>,
    pub unset: Vec<String>,
    /// `true` when the client must host no terminal or file tools.
    pub agent_hosts_tools: bool,
}

/// Pure: what the process environment becomes. The host-tools marker is read
/// and removed; a `CODEX_CONFIG` from the member is merged over any already in
/// the environment and cleaned of values Codex's strict parser rejects.
pub fn plan_env(
    kind: AdapterKind,
    inherited: &BTreeMap<String, String>,
    member: &BTreeMap<String, String>,
    tier: &BTreeMap<String, String>,
) -> EnvPlan {
    let mut set: BTreeMap<String, String> = adapter_env_defaults(kind).into_iter().collect();
    let mut runtime = BTreeMap::new();
    if let Some(existing) = inherited.get(CODEX_CONFIG) {
        runtime.insert(CODEX_CONFIG.to_owned(), existing.clone());
    }
    merge_into(&mut runtime, member.clone());
    for (k, v) in runtime {
        set.insert(k, v);
    }
    if let Some(raw) = set.get(CODEX_CONFIG).cloned() {
        match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(mut value) => {
                if !sanitize_codex_config(&mut value).is_empty() {
                    set.insert(CODEX_CONFIG.into(), value.to_string());
                }
            }
            // A config Codex could not read is not passed on.
            Err(_) => {
                set.remove(CODEX_CONFIG);
            }
        }
    }
    if kind == AdapterKind::Codex {
        // The Codeg bridge, if registered, is not for team runs (compat 7).
        let mut value = set.get(CODEX_CONFIG).and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or(serde_json::Value::Null);
        hide_codeg_bridge_codex(&mut value);
        set.insert(CODEX_CONFIG.into(), value.to_string());
    }
    let agent_hosts_tools = tier.get(HOST_TOOLS_ENV).is_some_and(|v| v == onehall_core::members::launch::HOST_TOOLS_AGENT);
    for (k, v) in tier {
        if k != HOST_TOOLS_ENV {
            set.insert(k.clone(), v.clone());
        }
    }
    EnvPlan { set, unset: vec![HOST_TOOLS_ENV.to_owned()], agent_hosts_tools }
}

pub struct Launched {
    pub session: Session,
    pub client: AcpClient,
    pub setup: SessionSetup,
    /// Things the owner may want to know (a replaced session, a mode set).
    pub notes: Vec<String>,
    pub agent_hosts_tools: bool,
}

fn inherited_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// Start the agent in `group` and open its session.
pub async fn start_agent(spec: LaunchSpec, group: &NativeGroup) -> Result<Launched, LaunchError> {
    let runtime = installed_adapter(&spec.adapters_root, spec.kind)
        .ok_or(LaunchError::NotInstalled(spec.kind.package_name()))?;
    let node = find_in_path("node").ok_or(LaunchError::NoNode)?;
    let mut command = adapter_command(&node, &runtime.package_dir).map_err(LaunchError::Spawn)?;
    let plan = plan_env(spec.kind, &inherited_env(), &spec.member_env, &spec.tier_env);
    for key in &plan.unset {
        command.env_remove(key);
    }
    command.envs(&plan.set);
    command
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = group.spawn(&mut command).map_err(|e| LaunchError::Spawn(e.to_string()))?;
    onehall_core::tasks::runtime::timing::mark_current("adapter_spawned");
    let stdin = child.stdin.take().ok_or_else(|| LaunchError::Spawn("no stdin".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| LaunchError::Spawn("no stdout".into()))?;
    let session = Session::new(spec.session.clone());
    let client = AcpClient::new(stdout, stdin, session.handler())
        .with_session_meta((spec.kind == AdapterKind::Claude).then(claude_session_meta));
    client
        .initialize(spec.handshake_timeout)
        .await
        .map_err(|e| LaunchError::Handshake(e.to_string()))?;
    let mcp = team_mcp_servers(&spec.mcp);
    let (setup, replaced) = open_session(
        &client,
        spec.open,
        spec.resume_id.as_deref(),
        Path::new(&spec.cwd),
        &mcp,
        false,
        BusyBudget::default(),
    )
    .await?;
    let mut notes = Vec::new();
    if replaced {
        notes.push("the earlier agent session was gone and was replaced".to_owned());
    }
    // The tier's mode is named, never left at the adapter's default.
    if require_mode(&setup, &spec.mode).map_err(LaunchError::Mode)? {
        client
            .set_mode(&setup.session_id, &spec.mode)
            .await
            .map_err(|e| LaunchError::Mode(format!("cannot set mode {}: {e}", spec.mode)))?;
    }
    for (id, wanted) in [("model", &spec.model), ("reasoning_effort", &spec.effort), ("effort", &spec.effort)] {
        if let (Some(value), Some(option)) = (wanted, setup.option(id)) {
            if option.current != *value && option.values.iter().any(|v| v.value == *value) {
                client
                    .set_option(&setup.session_id, id, value)
                    .await
                    .map_err(|e| LaunchError::Mode(format!("cannot set {id}: {e}")))?;
            }
        }
    }
    session.attach(client.clone(), setup.session_id.clone());
    // A killed leader stays a zombie inside its group until it is waited
    // for, and a zombie still counts as "alive" to the exit check: reap it.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(Launched { session, client, setup, notes, agent_hosts_tools: plan.agent_hosts_tools })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn launch_injects_member_env_defaults_and_removes_the_host_tools_marker() {
        let member = map(&[("ONEDESK_CLI_KEY", "k"), (CODEX_CONFIG, &json!({"developer_instructions":"manual"}).to_string())]);
        let tier = map(&[(HOST_TOOLS_ENV, "agent")]);
        let plan = plan_env(AdapterKind::Codex, &map(&[]), &member, &tier);
        assert_eq!(plan.set["ONEDESK_CLI_KEY"], "k");
        assert_eq!(plan.set["CODEX_ACP_PROMPT_SUGGESTIONS"], "false");
        assert!(plan.agent_hosts_tools);
        assert!(!plan.set.contains_key(HOST_TOOLS_ENV), "the marker is consumed, never set");
        assert!(plan.unset.contains(&HOST_TOOLS_ENV.to_owned()), "and removed even if inherited");
        let cfg: serde_json::Value = serde_json::from_str(&plan.set[CODEX_CONFIG]).unwrap();
        assert_eq!(cfg["developer_instructions"], "manual");
    }

    #[test]
    fn launch_all_tier_has_no_host_tools_marker_and_claude_gets_its_default() {
        let plan = plan_env(AdapterKind::Claude, &map(&[]), &map(&[]), &map(&[]));
        assert!(!plan.agent_hosts_tools);
        assert_eq!(plan.set["CLAUDE_CODE_STARTUP_FAILURE_RESULTS"], "1");
    }

    #[test]
    fn launch_codex_members_switch_the_codeg_bridge_off_and_claude_members_get_the_deny_meta() {
        let plan = plan_env(AdapterKind::Codex, &map(&[]), &map(&[]), &map(&[]));
        let cfg: serde_json::Value = serde_json::from_str(&plan.set[CODEX_CONFIG]).unwrap();
        assert_eq!(cfg["mcp_servers"]["onehall-codeg"]["enabled"], false);
        // Claude has no config env; its switch is the session meta (see AcpClient::with_session_meta).
        let plan = plan_env(AdapterKind::Claude, &map(&[]), &map(&[]), &map(&[]));
        assert!(!plan.set.contains_key(CODEX_CONFIG));
    }

    #[test]
    fn launch_member_codex_config_merges_over_the_inherited_one_and_is_cleaned() {
        let inherited = map(&[(CODEX_CONFIG, &json!({"model":"m","web_search_provider":"bogus"}).to_string())]);
        let member = map(&[(CODEX_CONFIG, &json!({"developer_instructions":"x"}).to_string())]);
        let plan = plan_env(AdapterKind::Codex, &inherited, &member, &map(&[]));
        let cfg: serde_json::Value = serde_json::from_str(&plan.set[CODEX_CONFIG]).unwrap();
        assert_eq!(cfg["model"], "m");
        assert_eq!(cfg["developer_instructions"], "x");
        assert!(cfg.get("web_search_provider").is_none());
    }

    #[test]
    fn launch_an_unreadable_codex_config_is_dropped() {
        let plan = plan_env(AdapterKind::Codex, &map(&[(CODEX_CONFIG, "{nope")]), &map(&[]), &map(&[]));
        let cfg: serde_json::Value = serde_json::from_str(&plan.set[CODEX_CONFIG]).unwrap();
        // Only the bridge switch is left; the unreadable part is gone.
        assert_eq!(cfg, json!({"mcp_servers": {"onehall-codeg": {"command": "true", "enabled": false}}}));
    }
}
