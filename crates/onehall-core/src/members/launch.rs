// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/members/launch.rs
//! What a team launch hands one member's agent process, besides the prompt:
//! the role manual and its own read-only OneDesk key; and what a permission
//! tier changes about the launch.
//!
//! Standalone change (决定记录 3): there is no Codex permission profile
//! (`:root = deny` etc.) and no Claude sandbox any more. Two tiers remain:
//! `all` (every request auto-allowed: Claude `bypassPermissions`, Codex full
//! access) and `workspace` (Codex only, its own `workspace-write` sandbox with
//! approvals off). The old `read_only` tier is refused.
use super::config::{read::Root, LaunchProfile};
use super::execution_policy::{self, Decision, Platform};
use crate::error::HallError;
use crate::permission::PermissionPolicy;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::PathBuf};

/// JSON merged into every Codex thread's config by codex-acp.
pub const CODEX_CONFIG: &str = "CODEX_CONFIG";
/// Launch marker for onehall-exec (P3 contract): with [`HOST_TOOLS_AGENT`],
/// the client hosts no terminal or file tools, so commands run inside the
/// agent's own process where its sandbox applies. Removed from the agent's
/// environment before it starts.
pub const HOST_TOOLS_ENV: &str = "ONEHALL_HOST_TOOLS";
pub const HOST_TOOLS_AGENT: &str = "agent";
const MAX_MANUAL_BYTES: u64 = 256 * 1024;
const MAX_KEY_BYTES: u64 = 4 * 1024;

fn invalid(message: &str) -> HallError {
    HallError::invalid_input(message.to_owned())
}

/// Environment for one member's agent process. Values may be secret; callers
/// must never log them.
pub async fn launch_env(profile: &LaunchProfile) -> Result<BTreeMap<String, String>, HallError> {
    // Refuse before any file is read or any process exists.
    let decision = execution_policy::decide(profile, Platform::current())?;
    let profile = profile.clone();
    tokio::task::spawn_blocking(move || launch_env_for(&profile, &decision))
        .await
        .map_err(|_| invalid("Member launch preparation failed"))?
}

/// The two permission tiers dispatched work runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Everything auto-allowed.
    All,
    /// Codex only: `workspace-write`, approvals off.
    Workspace,
}

impl Tier {
    /// The stored tier name of an intake rule. `read_only` was removed.
    pub fn parse(tier: &str) -> Result<Self, HallError> {
        match tier {
            "all" => Ok(Self::All),
            "workspace" => Ok(Self::Workspace),
            "read_only" => Err(invalid(
                "The read-only tier was removed; set this intake rule to \"workspace\" or \"all\"",
            )),
            _ => Err(invalid("Unknown permission tier")),
        }
    }
}

/// What a tier changes about a team launch: the ACP mode, who answers
/// permission cards (never a person: dispatched work must not wait on a card),
/// and limits. The tier can only narrow what the member's snapshot allows.
pub struct TierLaunch {
    pub mode: &'static str,
    pub permissions: PermissionPolicy,
    pub env: BTreeMap<String, String>,
}

/// The ACP mode a tier runs in. The engines' own default modes let the model
/// do things the tier does not name, so a tier always names its mode.
pub fn tier_mode(engine: &str, tier: &str) -> Result<&'static str, HallError> {
    Ok(match (engine, Tier::parse(tier)?) {
        ("claude_code", Tier::All) => "bypassPermissions",
        ("codex", Tier::All) => "agent-full-access",
        ("codex", Tier::Workspace) => "workspace-write",
        ("claude_code", Tier::Workspace) => {
            return Err(invalid(
                "Claude Code members run only in the \"allow everything\" tier",
            ))
        }
        _ => {
            return Err(invalid(
                "Intake rules run Claude Code or Codex members only",
            ))
        }
    })
}

/// Whether a member can honour a tier.
pub fn tier_supported(p: &LaunchProfile, tier: &str) -> Result<(), HallError> {
    tier_mode(&p.engine, tier).map(|_| ())
}

/// Narrows `p` to the tier and returns what the launch adds on top.
pub fn tier_launch(p: &mut LaunchProfile, tier: &str) -> Result<TierLaunch, HallError> {
    let mode = tier_mode(&p.engine, tier)?;
    match Tier::parse(tier)? {
        Tier::All => Ok(TierLaunch {
            mode,
            permissions: PermissionPolicy::Allow,
            env: BTreeMap::new(),
        }),
        Tier::Workspace => {
            // The rule allows edits anywhere in the workspace, whatever the
            // member declared; a new member declares no writes at all.
            p.access.write = vec!["**".into()];
            p.access.network = "none".into();
            Ok(TierLaunch {
                mode,
                // Codex asks nothing with approvals off; a card that still
                // appears is refused at once instead of waiting.
                permissions: PermissionPolicy::Deny,
                env: BTreeMap::from([(HOST_TOOLS_ENV.into(), HOST_TOOLS_AGENT.into())]),
            })
        }
    }
}

#[cfg(test)]
fn launch_env_blocking(p: &LaunchProfile) -> Result<BTreeMap<String, String>, HallError> {
    launch_env_for(p, &execution_policy::decide(p, Platform::current())?)
}

fn launch_env_for(
    p: &LaunchProfile,
    decision: &Decision,
) -> Result<BTreeMap<String, String>, HallError> {
    let cwd = PathBuf::from(&p.cwd);
    let root = Root::open(&cwd).map_err(|_| invalid("Member directory is unavailable"))?;
    // An explicit empty override also blocks an agent setting or server env
    // from lending another member's key to a no-key launch.
    let mut env = BTreeMap::from([("ONEDESK_CLI_KEY".into(), String::new())]);
    if decision.key && p.access.onedesk_key == "read" {
        let raw = root
            .read_fixed(".onedesk/cli-key", MAX_KEY_BYTES)
            .map_err(|_| invalid("The member's .onedesk/cli-key cannot be read safely"))?
            .ok_or_else(|| {
                invalid("This member declares onedesk_key: read but has no .onedesk/cli-key")
            })?;
        let raw = String::from_utf8(raw)
            .map_err(|_| invalid("The member's .onedesk/cli-key is not a single key"))?;
        let key = raw.trim();
        if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(invalid("The member's .onedesk/cli-key is not a single key"));
        }
        env.insert("ONEDESK_CLI_KEY".into(), key.to_owned());
        env.insert(
            "ONEDESK_URL".into(),
            std::env::var("ONEHALL_ONEDESK_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:8420".into()),
        );
    }
    if p.engine == "codex" {
        // Codex reads AGENTS.md itself; hand it CLAUDE.md when that is the
        // only manual.
        if let Some(manual) = role_manual(&root)? {
            env.insert(
                CODEX_CONFIG.into(),
                json!({ "developer_instructions": manual }).to_string(),
            );
        }
    }
    Ok(env)
}

/// `CLAUDE.md` for a Codex member whose directory has no `AGENTS.md`.
fn role_manual(root: &Root) -> Result<Option<String>, HallError> {
    let read = |name| {
        root.read_fixed(name, MAX_MANUAL_BYTES)
            .map_err(|_| invalid("The member's role manual cannot be read safely"))
    };
    if read("AGENTS.md")?.is_some() {
        return Ok(None);
    }
    read("CLAUDE.md")?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|_| invalid("The member's CLAUDE.md is not a readable manual"))
        })
        .transpose()
}

/// Merges a member's `CODEX_CONFIG` over one already in the agent settings,
/// key by key at the top level; every other variable is replaced.
pub fn merge_into(runtime: &mut BTreeMap<String, String>, member: BTreeMap<String, String>) {
    for (key, value) in member {
        if key == CODEX_CONFIG {
            if let (Some(Ok(Value::Object(mut base))), Ok(Value::Object(ours))) = (
                runtime.get(&key).map(|v| serde_json::from_str::<Value>(v)),
                serde_json::from_str::<Value>(&value),
            ) {
                base.extend(ours);
                runtime.insert(key, Value::Object(base).to_string());
                continue;
            }
        }
        runtime.insert(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::members::MemberAccess;
    use std::path::Path;

    // Production registration requires a canonical directory. macOS's usual
    // temporary root contains a /var alias, so fixtures must satisfy that same
    // contract instead of failing before exercising the launch behavior.
    fn directory() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    fn access(read: &[&str], write: &[&str], network: &str, key: &str) -> MemberAccess {
        MemberAccess {
            read: read.iter().map(|s| s.to_string()).collect(),
            write: write.iter().map(|s| s.to_string()).collect(),
            network: network.into(),
            onedesk_key: key.into(),
        }
    }

    fn profile(cwd: &Path) -> LaunchProfile {
        LaunchProfile {
            member_id: "fixture".into(),
            engine: "codex".into(),
            member_revision: 1,
            cwd: cwd.to_string_lossy().into_owned(),
            assistant_uid: None,
            mode: "read-only".into(),
            config: BTreeMap::new(),
            brief: String::new(),
            access: access(&["**"], &[], "none", "read"),
            execution_mode: None,
            capabilities: None,
        }
    }

    #[test]
    fn codex_gets_claude_md_as_its_manual_and_no_permission_profile() {
        let dir = directory();
        std::fs::write(dir.path().join("CLAUDE.md"), "# 研究生培养助手").unwrap();
        let mut p = profile(dir.path());
        p.access.onedesk_key = "none".into();
        let env = launch_env_blocking(&p).unwrap();
        let c: Value = serde_json::from_str(&env[CODEX_CONFIG]).unwrap();
        assert_eq!(c, json!({"developer_instructions": "# 研究生培养助手"}));
        // AGENTS.md wins: Codex reads it itself.
        std::fs::write(dir.path().join("AGENTS.md"), "agents").unwrap();
        assert!(!launch_env_blocking(&p).unwrap().contains_key(CODEX_CONFIG));
        // Claude Code reads CLAUDE.md itself.
        std::fs::remove_file(dir.path().join("AGENTS.md")).unwrap();
        p.engine = "claude_code".into();
        assert!(!launch_env_blocking(&p).unwrap().contains_key(CODEX_CONFIG));
    }

    #[test]
    fn the_key_comes_from_the_members_own_file_and_never_from_elsewhere() {
        let dir = directory();
        let mut p = profile(dir.path());
        p.engine = "claude_code".into();
        p.access = access(&["**"], &[], "local", "read");
        assert!(launch_env_blocking(&p).is_err());
        std::fs::create_dir(dir.path().join(".onedesk")).unwrap();
        std::fs::write(dir.path().join(".onedesk/cli-key"), "secret-key\n").unwrap();
        let env = launch_env_blocking(&p).unwrap();
        assert_eq!(env["ONEDESK_CLI_KEY"], "secret-key");
        assert!(env.contains_key("ONEDESK_URL"));
        p.access.onedesk_key = "none".into();
        p.engine = "codex".into();
        let env = launch_env_blocking(&p).unwrap();
        assert_eq!(env["ONEDESK_CLI_KEY"], "");
        assert!(!env.contains_key("ONEDESK_URL"));
    }

    #[test]
    fn key_and_manual_reads_are_bounded_regular_files() {
        let dir = directory();
        let p = profile(dir.path());
        std::fs::create_dir(dir.path().join(".onedesk")).unwrap();
        let key = dir.path().join(".onedesk/cli-key");
        let file = std::fs::File::create(&key).unwrap();
        file.set_len(MAX_KEY_BYTES + 1).unwrap();
        assert!(launch_env_blocking(&p).is_err());
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        assert!(launch_env_blocking(&p).is_err());
        std::fs::remove_dir(&key).unwrap();
        std::fs::write(key, "fixture-key").unwrap();
        let manual = dir.path().join("CLAUDE.md");
        let file = std::fs::File::create(&manual).unwrap();
        file.set_len(MAX_MANUAL_BYTES + 1).unwrap();
        assert!(launch_env_blocking(&p).is_err());
        std::fs::remove_file(&manual).unwrap();
        std::fs::create_dir(&manual).unwrap();
        assert!(launch_env_blocking(&p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_redirect_keys_or_manuals() {
        use std::os::unix::fs::symlink;
        let dir = directory();
        let outside = directory();
        std::fs::write(outside.path().join("cli-key"), "other-member-fixture").unwrap();
        std::fs::write(outside.path().join("manual"), "other-member-manual").unwrap();
        let mut p = profile(dir.path());
        symlink(outside.path(), dir.path().join(".onedesk")).unwrap();
        assert!(launch_env_blocking(&p).is_err());
        std::fs::remove_file(dir.path().join(".onedesk")).unwrap();
        std::fs::create_dir(dir.path().join(".onedesk")).unwrap();
        symlink(
            outside.path().join("cli-key"),
            dir.path().join(".onedesk/cli-key"),
        )
        .unwrap();
        assert!(launch_env_blocking(&p).is_err());
        p.access.onedesk_key = "none".into();
        for name in ["CLAUDE.md", "AGENTS.md"] {
            symlink(outside.path().join("manual"), dir.path().join(name)).unwrap();
            assert!(launch_env_blocking(&p).is_err());
            std::fs::remove_file(dir.path().join(name)).unwrap();
        }
        symlink(dir.path(), outside.path().join("linked-member")).unwrap();
        p.cwd = outside
            .path()
            .join("linked-member")
            .to_string_lossy()
            .into_owned();
        assert!(launch_env_blocking(&p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn key_and_manual_fifos_are_refused_without_waiting_for_a_writer() {
        use std::os::unix::ffi::OsStrExt;
        let dir = directory();
        std::fs::create_dir(dir.path().join(".onedesk")).unwrap();
        let mut p = profile(dir.path());
        for name in [".onedesk/cli-key", "CLAUDE.md", "AGENTS.md"] {
            let path = dir.path().join(name);
            let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: fixture path is a valid, live CString; mode is private.
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            assert!(launch_env_blocking(&p).is_err());
            std::fs::remove_file(path).unwrap();
            p.access.onedesk_key = "none".into();
        }
    }

    #[test]
    fn member_codex_config_merges_over_the_agent_setting() {
        let mut runtime = BTreeMap::from([
            ("CODEX_PATH".to_string(), "/bin/codex".to_string()),
            (
                CODEX_CONFIG.to_string(),
                r#"{"hooks":{"a":1},"web_search":"live"}"#.to_string(),
            ),
            ("ONEDESK_CLI_KEY".into(), "foreign-fixture-key".into()),
        ]);
        merge_into(
            &mut runtime,
            BTreeMap::from([
                (
                    CODEX_CONFIG.to_string(),
                    r#"{"web_search":"disabled"}"#.to_string(),
                ),
                ("ONEDESK_CLI_KEY".into(), String::new()),
            ]),
        );
        let merged: Value = serde_json::from_str(&runtime[CODEX_CONFIG]).unwrap();
        assert_eq!(merged["hooks"]["a"], 1);
        assert_eq!(merged["web_search"], "disabled");
        assert_eq!(runtime["CODEX_PATH"], "/bin/codex");
        assert_eq!(runtime["ONEDESK_CLI_KEY"], "");
    }

    #[test]
    fn two_tiers_name_their_mode_policy_and_limits() {
        let dir = directory();
        let mut claude = profile(dir.path());
        claude.engine = "claude_code".into();
        claude.access = access(&["**"], &["**"], "default", "none");

        let mut p = claude.clone();
        let t = tier_launch(&mut p, "all").unwrap();
        assert_eq!((t.mode, t.permissions), ("bypassPermissions", PermissionPolicy::Allow));
        assert!(t.env.is_empty());
        assert_eq!(p.access, claude.access);
        // Claude has no workspace tier: no sandbox (决定记录 3).
        assert!(tier_launch(&mut claude.clone(), "workspace").is_err());

        // A member that declared no writes can still edit its workspace.
        let mut codex = profile(dir.path());
        codex.access = access(&["**"], &[], "default", "none");
        let t = tier_launch(&mut codex, "workspace").unwrap();
        assert_eq!((t.mode, t.permissions), ("workspace-write", PermissionPolicy::Deny));
        assert_eq!(t.env[HOST_TOOLS_ENV], HOST_TOOLS_AGENT);
        assert_eq!(codex.access.write, vec!["**".to_string()]);
        assert_eq!(codex.access.network, "none");

        let mut codex = profile(dir.path());
        let t = tier_launch(&mut codex, "all").unwrap();
        assert_eq!((t.mode, t.permissions), ("agent-full-access", PermissionPolicy::Allow));
    }

    #[test]
    fn no_tier_ever_waits_for_a_person() {
        let dir = directory();
        for engine in ["codex", "claude_code"] {
            for tier in ["all", "workspace"] {
                let mut p = profile(dir.path());
                p.engine = engine.into();
                if let Ok(t) = tier_launch(&mut p, tier) {
                    assert_ne!(t.permissions, PermissionPolicy::Wait, "{engine} {tier}");
                }
            }
        }
    }

    #[test]
    fn removed_and_unknown_tiers_and_engines_are_refused() {
        let dir = directory();
        for tier in ["read_only", "", "sandbox", "ALL"] {
            assert!(tier_launch(&mut profile(dir.path()), tier).is_err(), "{tier}");
        }
        let mut other = profile(dir.path());
        other.engine = "gemini".into();
        assert!(tier_launch(&mut other, "all").is_err());
    }
}
