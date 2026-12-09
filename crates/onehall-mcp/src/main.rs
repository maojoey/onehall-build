//! onehall-mcp: a stdio MCP server that gives an agent the cross-hall tools
//! and calls back to the local `onehall-server`.
//!
//! The server address and this run's token come from `ONEHALL_MCP_URL` and
//! `ONEHALL_MCP_TOKEN`; the token stops working when the run ends. Messages
//! are newline-delimited JSON-RPC 2.0.
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL: &str = "2025-06-18";

/// Started by Codeg (`ONEHALL_MCP_MODE=codeg`): the caller is Codeg, not a
/// member working on cross-hall work, so there is nothing to reply to.
fn codeg_mode() -> bool {
    std::env::var("ONEHALL_MCP_MODE").is_ok_and(|m| m == "codeg")
}

fn tools_for(codeg: bool) -> Value {
    let mut all = tools();
    if codeg {
        if let Some(list) = all.as_array_mut() {
            list.retain(|t| t["name"] != "hall_reply");
        }
    }
    all
}

fn tools() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let files = json!({"type": "array", "items": {"type": "string"}, "description": "Files inside your working directory. Big files are fine: they go in resumable pieces (default limit 2 GiB each, 32 files); the work starts at the receiver once every file is in."});
    json!([
        {"name": "hall_list_halls", "description": "List the halls you can send work to.", "inputSchema": {"type": "object", "properties": {}}},
        {"name": "hall_list_members", "description": "List the members of this hall, or of another hall.", "inputSchema": {"type": "object", "properties": {"hall": s("Hall name; omit for this hall.")}}},
        {"name": "hall_dispatch", "description": "Send work to a hall (its head decides who does it) or to a named member. Returns a request_id at once; use hall_wait or hall_status for the result. Sending the same request_id again is safe. A forwarded request can pass at most 3 halls.", "inputSchema": {"type": "object", "required": ["title", "body"], "properties": {
            "target_hall": s("Hall name; omit for this hall."),
            "target_member": s("Member name; omit to let the hall head decide."),
            "title": s("One line."),
            "body": s("What to do, with everything the receiver needs."),
            "files": files,
            "mode": {"type": "string", "enum": ["queue", "steer"], "description": "queue (default) waits its turn and never interrupts a running turn; steer merges into the turn that is running now."},
            "request_id": s("Optional id that makes the send idempotent.")}}},
        {"name": "hall_status", "description": "The current state of a request you sent.", "inputSchema": {"type": "object", "required": ["request_id"], "properties": {"request_id": s("The id hall_dispatch returned.")}}},
        {"name": "hall_wait", "description": "Wait up to timeout_ms (max 50000) for a request to end. A timeout is not a failure: call again with the same request_id.", "inputSchema": {"type": "object", "required": ["request_id"], "properties": {"request_id": s("The id hall_dispatch returned."), "timeout_ms": {"type": "integer"}}}},
        {"name": "hall_cancel", "description": "Stop a request you sent. The receiver ends the work and everything it started.", "inputSchema": {"type": "object", "required": ["request_id"], "properties": {"request_id": s("The id hall_dispatch returned.")}}},
        {"name": "hall_reply", "description": "Hand back the result of the work you were given by another hall or member. Call it once, when you are done.", "inputSchema": {"type": "object", "required": ["text"], "properties": {"text": s("The result."), "files": files}}}
    ])
}

fn route(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "hall_list_halls" => "list_halls",
        "hall_list_members" => "list_members",
        "hall_dispatch" => "dispatch",
        "hall_status" => "status",
        "hall_wait" => "wait",
        "hall_cancel" => "cancel",
        "hall_reply" => "reply",
        _ => return None,
    })
}

/// Tool arguments use snake_case; the server's API uses camelCase.
fn camel(args: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (k, v) in args.as_object().cloned().unwrap_or_default() {
        let mut key = String::new();
        let mut up = false;
        for c in k.chars() {
            if c == '_' {
                up = true;
            } else if up {
                key.extend(c.to_uppercase());
                up = false;
            } else {
                key.push(c);
            }
        }
        out.insert(key, v);
    }
    Value::Object(out)
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 &&
        id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn origin_session(meta: &Value) -> Option<String> {
    // Codex can reuse an MCP process across threads. Attribution belongs to this call.
    if let Some(id) = meta.get("threadId") {
        return id.as_str().filter(|s| valid_session_id(s)).map(str::to_owned);
    }
    ["ONEHALL_ORIGIN_SESSION_ID", "CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"]
        .iter().find_map(|key| std::env::var(key).ok().filter(|id| valid_session_id(id)))
}

async fn call(http: &reqwest::Client, tool: &str, args: &Value, meta: &Value) -> Result<String, String> {
    let url = std::env::var("ONEHALL_MCP_URL").map_err(|_| "ONEHALL_MCP_URL is not set")?;
    let token = std::env::var("ONEHALL_MCP_TOKEN").map_err(|_| "ONEHALL_MCP_TOKEN is not set")?;
    let op = route(tool).filter(|_| !(codeg_mode() && tool == "hall_reply")).ok_or_else(|| format!("unknown tool {tool}"))?;
    let mut request = http
        .post(format!("{url}/mcp-api/{op}"))
        .bearer_auth(token)
        .json(&camel(args));
    if codeg_mode() && op == "dispatch" {
        if let Some(id) = origin_session(meta) {
            request = request.header("x-onehall-origin-session", id);
        }
    }
    let res = request.send()
        .await
        .map_err(|e| format!("the hall server is not reachable: {e}"))?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if status.as_u16() == 401 {
        return Err("this run is no longer allowed to use hall tools".into());
    }
    if !status.is_success() {
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or(text);
        return Err(message);
    }
    Ok(serde_json::from_str::<Value>(&text)
        .map(|v| serde_json::to_string_pretty(&v).unwrap_or(text.clone()))
        .unwrap_or(text))
}

async fn handle(http: &reqwest::Client, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "onehall", "version": env!("CARGO_PKG_VERSION")}
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools_for(codeg_mode())}),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            match call(http, name, &msg["params"]["arguments"], &msg["params"]["_meta"]).await {
                Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
                Err(e) => json!({"isError": true, "content": [{"type": "text", "text": e}]}),
            }
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[tokio::main]
async fn main() {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .expect("http client");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(reply) = handle(&http, &msg).await {
            let mut text = reply.to_string();
            text.push('\n');
            if stdout.write_all(text.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_is_scoped_to_the_current_tool_call() {
        for id in ["thread-one", "thread-two", "thread-one"] {
            assert_eq!(origin_session(&json!({"threadId": id})).as_deref(), Some(id));
        }
        for id in [json!(false), json!(""), json!("bad\nid"), json!("x".repeat(129))] {
            assert_eq!(origin_session(&json!({"threadId": id})), None);
        }
    }

    #[test]
    fn every_listed_tool_has_a_route_and_the_seven_names_are_stable() {
        let names: Vec<String> = tools().as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(
            names,
            ["hall_list_halls", "hall_list_members", "hall_dispatch", "hall_status", "hall_wait", "hall_cancel", "hall_reply"]
        );
        assert!(names.iter().all(|n| route(n).is_some()));
        assert!(route("hall_nope").is_none());
    }

    #[test]
    fn codeg_mode_has_no_reply_tool() {
        let names = |codeg| -> Vec<String> { tools_for(codeg).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect() };
        assert_eq!(names(false).len(), 7);
        assert_eq!(names(true).len(), 6);
        assert!(!names(true).contains(&"hall_reply".to_owned()));
    }

    #[test]
    fn snake_case_arguments_become_the_servers_camel_case() {
        let out = camel(&json!({"target_hall": "br", "request_id": "r", "timeout_ms": 5, "title": "t"}));
        assert_eq!(out, json!({"targetHall": "br", "requestId": "r", "timeoutMs": 5, "title": "t"}));
    }

    #[tokio::test]
    async fn the_protocol_answers_initialize_list_and_unknown_methods() {
        let http = reqwest::Client::new();
        let init = handle(&http, &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}})).await.unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "onehall");
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        let list = handle(&http, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await.unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 7);
        assert!(handle(&http, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await.is_none());
        let bad = handle(&http, &json!({"jsonrpc": "2.0", "id": 3, "method": "nope"})).await.unwrap();
        assert_eq!(bad["error"]["code"], -32601);
    }
}
