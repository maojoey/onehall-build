//! `onehall run`: one agent, one or more messages, no database. For trying an
//! engine and a permission tier by hand, and for the real-adapter checks of P3.
//!
//! ```text
//! onehall run --engine codex|claude_code --tier all|workspace --cwd DIR
//!             --data-dir DIR --prompt TEXT [--prompt TEXT ...] [--gap-ms N]
//!             [--cancel-after-ms N] [--policy allow|deny|fail] [--mode MODE]
//!             [--timeout-secs N] [--pause-before-kill-ms N]
//! ```
//! Prints one JSON line per message and one `{"end": ...}` line. The agent's
//! process group is killed at the end; `leftover` says whether anything
//! survived that.
use crate::{take_flag, usage};
use onehall_core::{members::launch, permission::PermissionPolicy};
use onehall_exec::{
    adapters::{cli::AdapterKind, store::default_root},
    compat::OpenKind,
    launch::{start_agent, LaunchSpec},
    process::NativeGroup,
    session::{SendOutcome, SessionConfig},
};
use serde_json::json;
use std::{path::PathBuf, time::Duration};

pub async fn run(mut args: Vec<String>, data_dir: Option<PathBuf>) -> i32 {
    let Some(data_dir) = data_dir else { usage() };
    let engine = take_flag(&mut args, "--engine").unwrap_or_else(|| usage());
    let tier = take_flag(&mut args, "--tier").unwrap_or_else(|| "all".into());
    let cwd = PathBuf::from(take_flag(&mut args, "--cwd").unwrap_or_else(|| usage()));
    let gap = take_flag(&mut args, "--gap-ms").and_then(|v| v.parse().ok()).unwrap_or(0u64);
    let cancel_after: Option<u64> = take_flag(&mut args, "--cancel-after-ms").and_then(|v| v.parse().ok());
    let policy = take_flag(&mut args, "--policy");
    let mode = take_flag(&mut args, "--mode");
    let pause: u64 = take_flag(&mut args, "--pause-before-kill-ms").and_then(|v| v.parse().ok()).unwrap_or(0);
    let timeout: u64 = take_flag(&mut args, "--timeout-secs").and_then(|v| v.parse().ok()).unwrap_or(300);
    let mut prompts = Vec::new();
    while let Some(p) = take_flag(&mut args, "--prompt") {
        prompts.push(p);
    }
    if prompts.is_empty() {
        usage();
    }
    let Some(kind) = AdapterKind::for_engine(&engine) else { usage() };
    let tier_mode = match launch::tier_mode(&engine, &tier) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{}", e.message);
            return 2;
        }
    };
    let (tier_policy, tier_env) = match launch::Tier::parse(&tier) {
        Ok(launch::Tier::All) => (PermissionPolicy::Allow, Default::default()),
        _ => (
            PermissionPolicy::Deny,
            std::collections::BTreeMap::from([(launch::HOST_TOOLS_ENV.to_owned(), launch::HOST_TOOLS_AGENT.to_owned())]),
        ),
    };
    let policy = policy.and_then(|p| PermissionPolicy::parse(&p)).unwrap_or(tier_policy);
    let group = NativeGroup::new().expect("group");
    let spec = LaunchSpec {
        kind,
        adapters_root: default_root(&data_dir),
        cwd,
        member_env: Default::default(),
        tier_env,
        mode: mode.unwrap_or_else(|| tier_mode.to_owned()),
        session: SessionConfig::new(kind, policy),
        open: OpenKind::New,
        resume_id: None,
        mcp: vec![],
        model: None,
        effort: None,
        handshake_timeout: Duration::from_secs(60),
    };
    let launched = match start_agent(spec, &group).await {
        Ok(l) => l,
        Err(e) => {
            println!("{}", json!({"error": e.to_string()}));
            return 1;
        }
    };
    println!("{}", json!({"started": {"session": launched.session.session_id(), "mode": launched.setup.current_mode, "hostsTools": launched.agent_hosts_tools}}));
    let session = launched.session.clone();
    let mut sends = Vec::new();
    for (i, text) in prompts.into_iter().enumerate() {
        let s = session.clone();
        sends.push(tokio::spawn(async move { (i, s.send(&text, &format!("cli-{i}")).await) }));
        if gap > 0 {
            tokio::time::sleep(Duration::from_millis(gap)).await;
        }
    }
    if let Some(ms) = cancel_after {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        session.cancel();
    }
    let mut code = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
    for handle in sends {
        match tokio::time::timeout_at(deadline, handle).await {
            Ok(Ok((i, Ok(outcome)))) => {
                let line = match outcome {
                    SendOutcome::Turn(t) => json!({"message": i, "outcome": "turn", "stop": format!("{:?}", t.stop.0),
                        "needsOwner": t.needs_owner, "text": t.text, "leftPending": t.left_pending}),
                    other => json!({"message": i, "outcome": format!("{other:?}")}),
                };
                println!("{line}");
            }
            Ok(Ok((i, Err(e)))) => {
                println!("{}", json!({"message": i, "error": e.to_string()}));
                code = 1;
            }
            _ => {
                println!("{}", json!({"timeout": true}));
                code = 1;
                break;
            }
        }
    }
    // A pause lets an outside check see what cancel alone left behind.
    if pause > 0 {
        println!("{}", json!({"paused": true}));
        tokio::time::sleep(Duration::from_millis(pause)).await;
    }
    let _ = group.kill_all();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first = group.any_alive();
    tokio::time::sleep(Duration::from_secs(3)).await;
    println!("{}", json!({"end": {"leftover": first, "leftoverAfter3s": group.any_alive()}}));
    code
}
