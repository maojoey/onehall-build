// Exercise the stdio boundary: different Codex threads may share a bridge.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

#[test]
fn consecutive_tool_calls_forward_only_their_own_host_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_onehall-mcp"))
        .env("ONEHALL_MCP_MODE", "codeg")
        .env("ONEHALL_MCP_TOKEN", "fixture")
        .env("ONEHALL_MCP_URL", format!("http://{addr}"))
        .env_remove("ONEHALL_ORIGIN_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for id in [Some("thread-one"), Some("thread-two"), None] {
        let mut params = json!({"name":"hall_dispatch","arguments":{"title":"test","body":"test","_meta":{"threadId":"user-input"}}});
        if let Some(id) = id {
            params["_meta"] = json!({"threadId":id});
        }
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params})).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut length = 0;
        let mut origin = None;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() { break; }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") { length = value.trim().parse().unwrap(); }
                if key.eq_ignore_ascii_case("x-onehall-origin-session") { origin = Some(value.trim().to_owned()); }
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"]["content"][0]["text"], "{}");
        assert_eq!(origin.as_deref(), id);
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}
