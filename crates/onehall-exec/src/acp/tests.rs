//! The client against a scripted agent on an in-memory pipe.
use super::client::*;
use super::rpc::CODE_CLOSED;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
struct Recorder {
    updates: Mutex<Vec<(String, Value)>>,
    permissions: Mutex<Vec<PermissionRequest>>,
    questions: Mutex<Vec<Value>>,
}

#[async_trait]
impl ClientHandler for Recorder {
    async fn session_update(&self, session_id: String, update: Value) {
        self.updates.lock().unwrap().push((session_id, update));
    }
    async fn permission(&self, request: PermissionRequest) -> PermissionReply {
        let pick = request.option_of(&["allow_once"]).map(|o| o.id.clone());
        self.permissions.lock().unwrap().push(request);
        pick.map(PermissionReply::Select).unwrap_or(PermissionReply::Cancelled)
    }
    async fn elicitation(&self, params: Value) -> ElicitationReply {
        self.questions.lock().unwrap().push(params);
        ElicitationReply::Decline
    }
}

/// Wire a client to a scripted agent. `script` gets every message the client
/// sends and a way to write lines back, and reads the client's replies.
fn connect<F, Fut>(script: F) -> (AcpClient, Arc<Recorder>)
where
    F: FnOnce(tokio::io::Lines<BufReader<tokio::io::DuplexStream>>, tokio::io::DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (client_w, agent_r) = duplex(64 * 1024);
    let (agent_w, client_r) = duplex(64 * 1024);
    let recorder = Arc::new(Recorder::default());
    let client = AcpClient::new(client_r, client_w, recorder.clone());
    tokio::spawn(script(BufReader::new(agent_r).lines(), agent_w));
    (client, recorder)
}

async fn send(w: &mut tokio::io::DuplexStream, v: Value) {
    w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
}

async fn next(r: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> Option<Value> {
    serde_json::from_str(&r.next_line().await.unwrap()?).ok()
}

#[tokio::test]
async fn client_initialize_and_new_session_read_modes_and_options() {
    let (client, _) = connect(|mut r, mut w| async move {
        while let Some(m) = next(&mut r).await {
            let id = m["id"].clone();
            match m["method"].as_str().unwrap() {
                "initialize" => {
                    assert_eq!(m["params"]["protocolVersion"], 1);
                    assert_eq!(m["params"]["clientCapabilities"]["terminal"], false);
                    assert_eq!(m["params"]["clientCapabilities"]["fs"]["readTextFile"], false);
                    send(&mut w, json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1}})).await
                }
                "session/new" => {
                    assert_eq!(m["params"]["cwd"], "/work");
                    assert_eq!(m["params"]["mcpServers"][0]["name"], "onehall");
                    assert_eq!(m["params"]["mcpServers"][0]["env"][0]["name"], "K");
                    send(&mut w, json!({"jsonrpc":"2.0","id":id,"result":{
                        "sessionId":"s1",
                        "modes":{"currentModeId":"agent","availableModes":[{"id":"agent"},{"id":"agent-full-access"}]},
                        "configOptions":[{"id":"model","category":"model","type":"select","currentValue":"a",
                            "options":[{"value":"a","name":"A"},{"group":"g","name":"G","options":[{"value":"b","name":"B"}]}]}]
                    }})).await
                }
                _ => {}
            }
        }
    });
    client.initialize(Duration::from_secs(5)).await.unwrap();
    let mcp = [McpStdio { name: "onehall".into(), command: "x".into(), args: vec![], env: vec![("K".into(), "V".into())] }];
    let s = client.new_session(Path::new("/work"), &mcp, None).await.unwrap();
    assert_eq!(s.session_id, "s1");
    assert!(s.has_mode("agent-full-access"));
    assert_eq!(s.current_mode.as_deref(), Some("agent"));
    let model = s.option("model").unwrap();
    assert_eq!(model.values.iter().map(|v| v.value.as_str()).collect::<Vec<_>>(), ["a", "b"]);
}

#[tokio::test]
async fn client_prompt_answers_permission_and_question_and_collects_updates() {
    let (client, rec) = connect(|mut r, mut w| async move {
        while let Some(m) = next(&mut r).await {
            if m["method"] != "session/prompt" {
                continue;
            }
            let id = m["id"].clone();
            send(&mut w, json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}})).await;
            send(&mut w, json!({"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{
                "sessionId":"s1","toolCall":{"toolCallId":"t1","title":"Run ls","kind":"execute"},
                "options":[{"optionId":"no","name":"No","kind":"reject_once"},{"optionId":"yes","name":"Yes","kind":"allow_once"}]}})).await;
            let reply = next(&mut r).await.unwrap();
            assert_eq!(reply["id"], 900);
            assert_eq!(reply["result"]["outcome"], json!({"outcome":"selected","optionId":"yes"}));
            send(&mut w, json!({"jsonrpc":"2.0","id":901,"method":"elicitation/create","params":{"mode":"form","message":"Which?","requestedSchema":{}}})).await;
            let reply = next(&mut r).await.unwrap();
            assert_eq!(reply["result"], json!({"action":"decline"}));
            send(&mut w, json!({"jsonrpc":"2.0","id":902,"method":"fs/read_text_file","params":{}})).await;
            let reply = next(&mut r).await.unwrap();
            assert_eq!(reply["error"]["code"], -32601);
            send(&mut w, json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})).await;
        }
    });
    assert_eq!(client.prompt("s1", "go", Some("m1")).await.unwrap(), StopReason::EndTurn);
    assert_eq!(rec.updates.lock().unwrap().len(), 1);
    assert_eq!(rec.permissions.lock().unwrap()[0].tool_kind.as_deref(), Some("execute"));
    assert_eq!(rec.questions.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn client_cancel_is_a_notification_and_the_prompt_still_answers() {
    let (client, _) = connect(|mut r, mut w| async move {
        let mut prompt_id = None;
        while let Some(m) = next(&mut r).await {
            match m["method"].as_str() {
                Some("session/prompt") => prompt_id = Some(m["id"].clone()),
                Some("session/cancel") => {
                    assert!(m.get("id").is_none(), "cancel must be a notification");
                    send(&mut w, json!({"jsonrpc":"2.0","id":prompt_id.take().unwrap(),"result":{"stopReason":"cancelled"}})).await;
                }
                _ => {}
            }
        }
    });
    let c2 = client.clone();
    let turn = tokio::spawn(async move { c2.prompt("s1", "long", None).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.cancel("s1");
    assert_eq!(turn.await.unwrap().unwrap(), StopReason::Cancelled);
}

#[tokio::test]
async fn client_fork_resume_load_and_steer_use_the_right_methods() {
    let (client, _) = connect(|mut r, mut w| async move {
        while let Some(m) = next(&mut r).await {
            let id = m["id"].clone();
            let result = match m["method"].as_str().unwrap() {
                "session/fork" => {
                    assert_eq!(m["params"]["mcpServers"][0]["name"], "onehall", "fork carries the MCP servers");
                    json!({"sessionId":"child"})
                }
                "session/resume" | "session/load" => json!({}),
                "_session/steering" => {
                    assert_eq!(m["params"]["_meta"]["steering"]["idleBehavior"], "promptRequired");
                    json!({"outcome":"promptRequired"})
                }
                "_session/async_task/stop" => json!({"stopped":true}),
                other => panic!("unexpected {other}"),
            };
            send(&mut w, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
        }
    });
    let mcp = [McpStdio { name: "onehall".into(), command: "x".into(), args: vec![], env: vec![] }];
    assert_eq!(client.fork_session("p", Path::new("/w"), &mcp).await.unwrap().session_id, "child");
    assert_eq!(client.resume_session("p", Path::new("/w"), &[]).await.unwrap().session_id, "p");
    assert_eq!(client.load_session("p", Path::new("/w"), &[]).await.unwrap().session_id, "p");
    assert_eq!(client.steer("p", "more").await.unwrap(), SteerOutcome::PromptRequired);
    assert!(client.stop_async_task("p", "t").await.unwrap());
}

#[tokio::test]
async fn client_a_closed_agent_fails_waiting_calls_and_later_calls() {
    let (client, _) = connect(|mut r, _w| async move {
        let _ = next(&mut r).await; // read one request, then drop everything
    });
    let err = client.prompt("s1", "x", None).await.unwrap_err();
    assert_eq!(err.code, CODE_CLOSED);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(client.is_closed());
    assert!(client.set_mode("s1", "m").await.unwrap_err().is_closed());
}

#[tokio::test]
async fn client_startup_failure_reason_survives_in_the_error() {
    let (client, _) = connect(|mut r, mut w| async move {
        let m = next(&mut r).await.unwrap();
        send(&mut w, json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32603,"message":"Invalid proxy URL","data":{"startupFailureReason":"proxy_invalid"}}})).await;
    });
    let err = client.new_session(Path::new("/w"), &[], None).await.unwrap_err();
    assert_eq!(err.startup_failure_reason(), Some("proxy_invalid"));
    assert!(err.to_string().contains("proxy_invalid"));
}

#[tokio::test]
async fn client_session_meta_rides_on_every_way_of_opening_a_session() {
    let meta = crate::compat::claude_session_meta();
    let (client, _) = connect(|mut r, mut w| async move {
        while let Some(m) = next(&mut r).await {
            let method = m["method"].as_str().unwrap().to_owned();
            assert_eq!(
                m["params"]["_meta"]["claudeCode"]["options"]["disallowedTools"],
                json!(["mcp__onehall-codeg"]),
                "{method} carries the deny list"
            );
            let result = if method == "session/new" || method == "session/fork" { json!({"sessionId":"s"}) } else { json!({}) };
            send(&mut w, json!({"jsonrpc":"2.0","id":m["id"],"result":result})).await;
        }
    });
    let client = client.with_session_meta(Some(meta));
    client.new_session(Path::new("/w"), &[], None).await.unwrap();
    client.load_session("p", Path::new("/w"), &[]).await.unwrap();
    client.resume_session("p", Path::new("/w"), &[]).await.unwrap();
    client.fork_session("p", Path::new("/w"), &[]).await.unwrap();
}
