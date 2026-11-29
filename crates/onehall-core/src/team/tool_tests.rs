// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/team/tool_tests.rs
//! Model content tools against the real runtime fixture, exchange ledger and
//! blob store. Only the branch side is exercised: HQ staging produces the
//! manifest, and the bytes are received through the same core calls the v2
//! wire handler uses.
//
// Standalone P2: the tests that need the HQ fixture from
// `exchange/wire_tests.rs` (HTTP routes, P4) move there with it; only the
// pure tool-contract tests stay.
use crate::team::mcp;
use serde_json::{json, Value};

fn uid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[test]
fn tool_arguments_never_carry_identity_paths_or_addresses() {
    for (tool, args) in [
        ("hall_list_inputs", json!({})),
        ("hall_list_outputs", json!({})),
        (
            "hall_read_input",
            json!({"objectId": uid(), "offset": 0, "maxBytes": 100}),
        ),
        ("hall_read_input", json!({"objectId": uid()})),
        ("hall_submit_output", json!({"slotId": uid()})),
    ] {
        assert!(mcp::input(tool, args).is_ok(), "{tool}");
    }
    for forged in [
        "taskId",
        "attemptId",
        "runId",
        "path",
        "outputPath",
        "branchAddress",
        "action",
        "dispatchId",
    ] {
        for (tool, base) in [
            ("hall_list_inputs", json!({})),
            ("hall_list_outputs", json!({})),
            ("hall_read_input", json!({"objectId": uid()})),
            ("hall_submit_output", json!({"slotId": uid()})),
        ] {
            let mut args = base;
            args.as_object_mut()
                .unwrap()
                .insert(forged.into(), json!("x"));
            assert!(mcp::input(tool, args).is_err(), "{tool} accepted {forged}");
        }
    }
    // Snake-case and wrong-typed arguments do not slip through either.
    assert!(mcp::input("hall_read_input", json!({"object_id": uid()})).is_err());
    assert!(mcp::input("hall_read_input", json!({"objectId": uid(), "offset": -1})).is_err());
    assert!(mcp::input("hall_submit_output", json!({"slotId": 7})).is_err());
}

#[test]
fn only_these_tools_are_member_tools_and_only_they_are_auto_allowed() {
    let names = [
        "hall_list_inputs",
        "hall_list_outputs",
        "hall_read_input",
        "hall_submit_output",
    ];
    for name in names {
        assert!(mcp::member_tool(name) && !mcp::pm_tool(name));
        // Codex card shape: server + tool + arguments.
        assert!(mcp::auto_allowed(
            &json!({"server":"codeg-mcp","tool":name,"arguments":{}})
        ));
        assert!(!mcp::auto_allowed(
            &json!({"server":"other","tool":name,"arguments":{}})
        ));
        // Claude Code card shape: the full tool name.
        assert!(mcp::auto_allowed_tool_name(&format!(
            "mcp__codeg-mcp__{name}"
        )));
        assert!(!mcp::auto_allowed_tool_name(&format!("mcp__other__{name}")));
        assert!(!mcp::auto_allowed_tool_name(&format!(
            "mcp__codeg-mcp__{name}2"
        )));
    }
    // Ordinary tools of the same server are not swept in by the new ones.
    for other in [
        "delegate_to_agent",
        "hall_read_inputs",
        "hall_submit",
        "computer_click",
    ] {
        assert!(!mcp::member_tool(other) && !mcp::pm_tool(other));
        assert!(!mcp::auto_allowed(
            &json!({"server":"codeg-mcp","tool":other,"arguments":{}})
        ));
        assert!(!mcp::auto_allowed_tool_name(&format!(
            "mcp__codeg-mcp__{other}"
        )));
    }
    let schemas = mcp::schemas();
    for name in names {
        let schema = schemas.iter().find(|s| s["name"] == name).expect("schema");
        assert_eq!(schema["inputSchema"]["additionalProperties"], false);
        let props = schema["inputSchema"]["properties"].as_object().unwrap();
        assert!(props
            .keys()
            .all(|k| ["objectId", "offset", "maxBytes", "slotId"].contains(&k.as_str())));
    }
    let _: Value = json!(null);
}
