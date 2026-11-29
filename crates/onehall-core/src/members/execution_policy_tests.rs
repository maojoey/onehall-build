// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/members/execution_policy_tests.rs
//! Pure policy tests, rewritten for the standalone rules: no sandbox, no
//! bridge, `restricted` retired. A simulated platform proves the decision path
//! only.
use super::*;
use crate::members::MemberAccess;
use serde_json::json;
use std::collections::BTreeMap;

fn profile(engine: &str, mode: Option<ExecutionMode>) -> LaunchProfile {
    LaunchProfile {
        member_id: "fixture".into(),
        engine: engine.into(),
        member_revision: 1,
        cwd: "/fixture".into(),
        assistant_uid: None,
        mode: "read-only".into(),
        config: BTreeMap::new(),
        brief: String::new(),
        access: MemberAccess {
            read: vec!["**".into()],
            write: vec![],
            network: "none".into(),
            onedesk_key: "none".into(),
        },
        execution_mode: mode,
        capabilities: mode.map(|m| capabilities(engine, Some(m), Platform::Macos)),
    }
}

#[test]
fn modes_and_capabilities_use_the_published_json() {
    assert_eq!(
        serde_json::to_value(ExecutionMode::LocalAssistant).unwrap(),
        json!("local_assistant")
    );
    // The retired value still parses, so 0.40.x snapshots load.
    assert_eq!(
        serde_json::from_value::<ExecutionMode>(json!("restricted")).unwrap(),
        ExecutionMode::Restricted
    );
    for raw in ["bypass", "auto", "Restricted", ""] {
        assert!(serde_json::from_value::<ExecutionMode>(json!(raw)).is_err());
    }
    let caps = capabilities("codex", Some(ExecutionMode::LocalAssistant), Platform::Linux);
    assert_eq!(
        serde_json::to_value(&caps).unwrap(),
        json!({
            "readBoundary": "not_enforced", "writeBoundary": "not_enforced",
            "networkBoundary": "not_enforced", "permissionRequests": "supported",
            "hallIdentity": true, "hallReport": true,
            "exitCoverage": "linux_cgroup_v2",
            "engineVersion": null, "adapterVersion": null, "evidenceId": null
        })
    );
    let mut forged = serde_json::to_value(&caps).unwrap();
    forged["sandbox"] = json!("verified");
    assert!(serde_json::from_value::<ExecutionCapabilities>(forged).is_err());
}

#[test]
fn a_member_without_a_mode_is_no_longer_restricted() {
    assert_eq!(effective_mode("codex", None), None);
    assert_eq!(effective_mode("claude_code", None), None);
    let legacy = capabilities("codex", None, Platform::Linux);
    assert_eq!(legacy.read_boundary, Enforcement::Unknown);
    assert_eq!(legacy.permission_requests, PermissionRequests::Unknown);
    for engine in ["codex", "claude_code"] {
        let d = decide(&profile(engine, None), Platform::Windows).unwrap();
        assert_eq!(d, Decision { mode: None, key: true }, "{engine}");
    }
}

#[test]
fn restricted_snapshots_are_refused_everywhere() {
    for engine in ["codex", "claude_code"] {
        for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
            let mut p = profile(engine, Some(ExecutionMode::Restricted));
            assert!(decide(&p, platform).is_err(), "{engine} {platform:?}");
            p.capabilities = None;
            assert!(decide(&p, platform).is_err());
        }
    }
    let caps = capabilities("codex", Some(ExecutionMode::Restricted), Platform::Linux);
    assert!(!consistent("codex", ExecutionMode::Restricted, &caps));
}

#[test]
fn forged_stored_claims_are_inconsistent() {
    let local = capabilities("codex", Some(ExecutionMode::LocalAssistant), Platform::Linux);
    assert!(consistent("codex", ExecutionMode::LocalAssistant, &local));
    let tweak = |base: &ExecutionCapabilities, f: fn(&mut ExecutionCapabilities)| {
        let mut c = base.clone();
        f(&mut c);
        c
    };
    for forged in [
        tweak(&local, |c| c.network_boundary = Enforcement::Verified),
        tweak(&local, |c| c.read_boundary = Enforcement::Unknown),
        tweak(&local, |c| c.evidence_id = Some("invented".into())),
        tweak(&local, |c| c.engine_version = Some("codex-cli 0.163.0".into())),
        tweak(&local, |c| c.hall_identity = false),
    ] {
        assert!(!consistent("codex", ExecutionMode::LocalAssistant, &forged));
    }
}

#[test]
fn local_assistant_never_gets_the_key() {
    for engine in ["codex", "claude_code"] {
        let mut p = profile(engine, Some(ExecutionMode::LocalAssistant));
        p.capabilities = Some(capabilities(engine, p.execution_mode, Platform::Windows));
        let d = decide(&p, Platform::Windows).unwrap();
        assert_eq!(d.mode, Some(ExecutionMode::LocalAssistant));
        assert!(!d.key, "{engine}");
        p.access.onedesk_key = "read".into();
        assert!(decide(&p, Platform::Windows).is_err());
    }
}

#[test]
fn changed_capabilities_require_a_new_snapshot() {
    let p = profile("codex", Some(ExecutionMode::LocalAssistant));
    assert!(decide(&p, Platform::Macos).is_ok());
    // Frozen on one platform, launched on another: the exit coverage differs.
    assert!(decide(&p, Platform::Linux).is_err());
    // Capabilities cannot exist without a chosen mode.
    let mut orphan = profile("claude_code", None);
    orphan.capabilities = Some(capabilities("claude_code", None, Platform::Macos));
    assert!(decide(&orphan, Platform::Macos).is_err());
}
