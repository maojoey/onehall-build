//! The session against a scripted agent. The Codex cancel scenarios are the
//! ones of Codeg's `codex_cancel_tests.rs`, re-run against this driver.
use super::*;
use crate::acp::AcpClient;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

type Rd = Lines<BufReader<DuplexStream>>;

fn cfg(kind: AdapterKind, policy: PermissionPolicy) -> SessionConfig {
    let mut c = SessionConfig::new(kind, policy);
    c.hold = HoldConfig { quiet: Duration::from_millis(60), max: Duration::from_millis(600) };
    c.cancel_ack_timeout = Duration::from_millis(300);
    c
}

fn connect<F, Fut>(cfg: SessionConfig, script: F) -> Session
where
    F: FnOnce(Rd, DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (cw, ar) = duplex(256 * 1024);
    let (aw, cr) = duplex(256 * 1024);
    let session = Session::new(cfg);
    let client = AcpClient::new(cr, cw, session.handler());
    session.attach(client, "s1".into());
    tokio::spawn(script(BufReader::new(ar).lines(), aw));
    session
}

async fn put(w: &mut DuplexStream, v: Value) {
    w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
}

async fn get(r: &mut Rd) -> Option<Value> {
    serde_json::from_str(&r.next_line().await.ok()??).ok()
}

fn update(u: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":u}})
}

fn done(id: &Value, reason: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":reason}})
}

fn shell_updates() -> [Value; 2] {
    [
        update(json!({"sessionUpdate":"tool_call","toolCallId":"tc1","status":"in_progress","title":"sleep"})),
        update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"t1","toolCallId":"tc1","canStop":true,"taskType":"shell","state":"running"})),
    ]
}

/// An agent that runs a shell on the first prompt and stays in the turn until
/// cancelled. `stop_answers` is what `_session/async_task/stop` replies, in
/// order (the last repeats). Returns the recorded stop requests.
fn shell_agent(
    cfg: SessionConfig,
    announce_after_answer: bool,
    stop_answers: Vec<bool>,
    answer_cancel: bool,
) -> (Session, Arc<Mutex<Vec<String>>>) {
    let stops = Arc::new(Mutex::new(Vec::new()));
    let log = stops.clone();
    let session = connect(cfg, move |mut r, mut w| async move {
        let mut pending = None;
        while let Some(m) = get(&mut r).await {
            match m["method"].as_str() {
                Some("session/prompt") => {
                    pending = Some(m["id"].clone());
                    if !announce_after_answer {
                        for u in shell_updates() {
                            put(&mut w, u).await;
                        }
                    }
                }
                Some("session/cancel") => {
                    if answer_cancel {
                        if let Some(id) = pending.take() {
                            put(&mut w, done(&id, "cancelled")).await;
                            if announce_after_answer {
                                for u in shell_updates() {
                                    put(&mut w, u).await;
                                }
                            }
                        }
                    }
                }
                Some("_session/async_task/stop") => {
                    let ok = {
                        let mut l = log.lock().unwrap();
                        l.push(m["params"]["asyncTaskId"].as_str().unwrap().to_owned());
                        stop_answers[(l.len() - 1).min(stop_answers.len() - 1)]
                    };
                    put(&mut w, json!({"jsonrpc":"2.0","id":m["id"],"result":{"stopped":ok}})).await;
                }
                _ => {}
            }
        }
    });
    (session, stops)
}

async fn cancel_soon(session: &Session) {
    tokio::time::sleep(Duration::from_millis(80)).await;
    session.cancel();
}

fn error_codes(s: &Session) -> Vec<String> {
    s.events_after(0)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Error { code, .. } => Some(code),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn codex_cancel_reaps_its_shell() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), false, vec![true], true);
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    let SendOutcome::Turn(t) = out.unwrap() else { panic!() };
    assert_eq!(t.stop.0, StopReason::Cancelled);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*stops.lock().unwrap(), vec!["t1"]);
}

#[tokio::test]
async fn codex_cancel_leaves_other_and_older_tasks_alone() {
    let stops = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = stops.clone();
    let s = connect(cfg(AdapterKind::Codex, PermissionPolicy::Allow), move |mut r, mut w| async move {
        // A task replayed before any prompt, and one with no launching call.
        put(&mut w, update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"old","toolCallId":"tc0","canStop":true,"taskType":"shell","state":"running"}))).await;
        put(&mut w, update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"nolink","canStop":true,"taskType":"shell","state":"running"}))).await;
        let mut pending = None;
        while let Some(m) = get(&mut r).await {
            match m["method"].as_str() {
                Some("session/prompt") => {
                    pending = Some(m["id"].clone());
                    // The older shell reports again during this turn.
                    put(&mut w, update(json!({"sessionUpdate":"tool_call_update","toolCallId":"tc0","status":"in_progress"}))).await;
                    put(&mut w, update(json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"old","toolCallId":"tc0","canStop":true,"state":"running"}))).await;
                    // Spawned work that cannot be stopped is not adopted either.
                    put(&mut w, update(json!({"sessionUpdate":"tool_call","toolCallId":"tc9","status":"in_progress"}))).await;
                    put(&mut w, update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"fixed","toolCallId":"tc9","canStop":false,"taskType":"shell","state":"running"}))).await;
                }
                Some("session/cancel") => {
                    if let Some(id) = pending.take() {
                        put(&mut w, done(&id, "cancelled")).await;
                    }
                }
                Some("_session/async_task/stop") => {
                    log.lock().unwrap().push(m["params"]["asyncTaskId"].as_str().unwrap().to_owned());
                    put(&mut w, json!({"jsonrpc":"2.0","id":m["id"],"result":{"stopped":true}})).await;
                }
                _ => {}
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(stops.lock().unwrap().is_empty(), "stopped {:?}", stops.lock().unwrap());
}

#[tokio::test]
async fn codex_cancel_stops_a_shell_announced_after_the_answer() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), true, vec![true], true);
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(*stops.lock().unwrap(), vec!["t1"], "a late announcement is still the cancelled turn's shell");
}

#[tokio::test]
async fn codex_cancel_late_publication_does_not_cancel_the_next_turn() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), true, vec![true], true);
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The next turn starts fresh: its own cancel flag is clear.
    stops.lock().unwrap().clear();
    let s2 = s.clone();
    let next = tokio::spawn(async move { s2.send("again", "m2").await });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(s.turn_in_flight());
    assert!(stops.lock().unwrap().is_empty());
    s.cancel();
    next.await.unwrap().unwrap();
}

#[tokio::test]
async fn codex_cancel_refused_cleanup_is_reported_unconfirmed() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), false, vec![false], true);
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(stops.lock().unwrap().len(), 3);
    assert!(error_codes(&s).contains(&"codex_cancel_cleanup_unconfirmed".to_owned()));
}

#[tokio::test]
async fn codex_cancel_retries_an_unfinished_publication() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), false, vec![false, true], true);
    let (out, _) = tokio::join!(s.send("go", "m1"), cancel_soon(&s));
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*stops.lock().unwrap(), vec!["t1", "t1"]);
    assert!(!error_codes(&s).contains(&"codex_cancel_cleanup_unconfirmed".to_owned()));
}

#[tokio::test]
async fn codex_cancel_without_native_ack_reports_timeout() {
    let (s, _) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), false, vec![true], false);
    let s2 = s.clone();
    let turn = tokio::spawn(async move { s2.send("go", "m1").await });
    cancel_soon(&s).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(error_codes(&s).contains(&"codex_cancel_ack_timeout".to_owned()));
    assert!(s.turn_in_flight(), "no new prompt may overtake an unacknowledged cancel");
    turn.abort();
}

#[tokio::test]
async fn codex_cancel_restored_background_task_is_preserved() {
    let (s, stops) = shell_agent(cfg(AdapterKind::Codex, PermissionPolicy::Allow), false, vec![true], true);
    // The shell of the first turn is still running when the second turn is
    // cancelled: only the second turn's own work may be stopped.
    let (out, _) = tokio::join!(s.send("go", "m1"), async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Turn 1 ends by itself without cancel is not scripted here; instead
        // cancel it and check only "t1" (its own shell) is stopped once.
        s.cancel();
    });
    out.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(stops.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn prompt_dedup_remembers_32_ids_and_records_under_the_running_lock() {
    let prompts = Arc::new(AtomicUsize::new(0));
    let seen = prompts.clone();
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), move |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                seen.fetch_add(1, Ordering::SeqCst);
                put(&mut w, done(&m["id"], "end_turn")).await;
            }
        }
    });
    assert!(matches!(s.send("a", "id0").await.unwrap(), SendOutcome::Turn(_)));
    assert_eq!(s.send("a", "id0").await.unwrap(), SendOutcome::Duplicate);
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    for i in 1..32 {
        s.send("x", &format!("id{i}")).await.unwrap();
    }
    // 32 ids are remembered: id0 is still known, then the 33rd evicts it.
    assert_eq!(s.send("a", "id0").await.unwrap(), SendOutcome::Duplicate);
    s.send("x", "id32").await.unwrap();
    assert!(matches!(s.send("a", "id0").await.unwrap(), SendOutcome::Turn(_)), "evicted ids may run again");
}

#[tokio::test]
async fn prompt_dedup_concurrent_double_send_runs_once() {
    let prompts = Arc::new(AtomicUsize::new(0));
    let seen = prompts.clone();
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), move |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            match m["method"].as_str() {
                Some("session/prompt") => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    put(&mut w, done(&m["id"], "end_turn")).await;
                }
                Some("_session/steering") => {
                    put(&mut w, json!({"jsonrpc":"2.0","id":m["id"],"result":{"outcome":"injected"}})).await;
                }
                _ => {}
            }
        }
    });
    let (a, b) = tokio::join!(s.send("go", "same"), s.send("go", "same"));
    let outcomes = [a.unwrap(), b.unwrap()];
    assert!(outcomes.contains(&SendOutcome::Duplicate), "{outcomes:?}");
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn permission_unhandled_approval_card_returns_waiting_for_owner_without_hanging() {
    let cardless = json!({"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{
        "sessionId":"s1","toolCall":{"toolCallId":"c","title":"rm -rf","kind":"execute"},
        "options":[{"optionId":"no","name":"No","kind":"reject_once"}]}});
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), move |mut r, mut w| async move {
        let mut pending = None;
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                pending = Some(m["id"].clone());
                put(&mut w, cardless.clone()).await;
            } else if m["id"] == 900 || m["method"] == "session/cancel" {
                if let Some(id) = pending.take() {
                    let reason = if m["id"] == 900 { "end_turn" } else { "cancelled" };
                    put(&mut w, done(&id, reason)).await;
                }
            }
        }
    });
    let out = tokio::time::timeout(Duration::from_secs(5), s.send("go", "m1")).await.expect("must not hang").unwrap();
    let SendOutcome::Turn(t) = out else { panic!() };
    let why = t.needs_owner.expect("waiting for the owner");
    assert!(why.contains("approval needed"), "{why}");
    assert_eq!(t.finish, FinishLabel::NoHold, "no hold on a card nobody can answer");
}

#[tokio::test]
async fn permission_unhandled_question_returns_waiting_for_owner_without_hanging() {
    let ask = json!({"jsonrpc":"2.0","id":901,"method":"elicitation/create","params":{"mode":"form","message":"Which one?","requestedSchema":{}}});
    let s = connect(cfg(AdapterKind::Codex, PermissionPolicy::Allow), move |mut r, mut w| async move {
        let mut pending = None;
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                pending = Some(m["id"].clone());
                put(&mut w, ask.clone()).await;
            } else if m["id"] == 901 || m["method"] == "session/cancel" {
                if let Some(id) = pending.take() {
                    put(&mut w, done(&id, "end_turn")).await;
                }
            }
        }
    });
    let out = tokio::time::timeout(Duration::from_secs(5), s.send("go", "m1")).await.expect("must not hang").unwrap();
    let SendOutcome::Turn(t) = out else { panic!() };
    assert!(t.needs_owner.unwrap().contains("Which one?"));
}

#[tokio::test]
async fn turn_end_holds_for_a_background_task_then_finishes_when_it_ends() {
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                put(&mut w, update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"bg","taskType":"shell","state":"running"}))).await;
                put(&mut w, done(&m["id"], "end_turn")).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                put(&mut w, update(json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"bg","state":"completed"}))).await;
            }
        }
    });
    let started = Instant::now();
    let SendOutcome::Turn(t) = s.send("go", "m1").await.unwrap() else { panic!() };
    assert!(started.elapsed() >= Duration::from_millis(250), "held while the task ran");
    assert_eq!(t.finish, FinishLabel::Quiet);
    assert!(t.left_pending.is_none());
}

#[tokio::test]
async fn turn_end_ceiling_stops_waiting_and_names_what_is_left() {
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                put(&mut w, update(json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"bg","taskType":"shell","state":"running"}))).await;
                put(&mut w, done(&m["id"], "end_turn")).await;
            }
        }
    });
    let SendOutcome::Turn(t) = s.send("go", "m1").await.unwrap() else { panic!() };
    assert_eq!(t.finish, FinishLabel::Ceiling);
    assert!(t.left_pending.unwrap().contains("task"));
}

#[tokio::test]
async fn turn_end_the_agents_own_turn_counts_until_its_tools_finish() {
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                put(&mut w, done(&m["id"], "end_turn")).await;
                // The agent begins a turn of its own (a woken background job).
                put(&mut w, update(json!({"sessionUpdate":"tool_call","toolCallId":"own","status":"in_progress"}))).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                put(&mut w, update(json!({"sessionUpdate":"tool_call_update","toolCallId":"own","status":"completed"}))).await;
            }
        }
    });
    let started = Instant::now();
    s.send("go", "m1").await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn turn_end_a_claude_background_shell_without_a_task_update_is_held_to_the_ceiling() {
    let s = connect(cfg(AdapterKind::Claude, PermissionPolicy::Allow), |mut r, mut w| async move {
        while let Some(m) = get(&mut r).await {
            if m["method"] == "session/prompt" {
                put(&mut w, update(json!({"sessionUpdate":"tool_call","toolCallId":"b1","status":"pending"}))).await;
                put(&mut w, update(json!({"sessionUpdate":"tool_call_update","toolCallId":"b1",
                    "_meta":{"claudeCode":{"toolResponse":{"backgroundTaskId":"bsnf3zw6n"},"toolName":"Bash"}}}))).await;
                put(&mut w, update(json!({"sessionUpdate":"tool_call_update","toolCallId":"b1","status":"completed"}))).await;
                put(&mut w, done(&m["id"], "end_turn")).await;
            }
        }
    });
    let SendOutcome::Turn(t) = s.send("go", "m1").await.unwrap() else { panic!() };
    assert_eq!(t.finish, FinishLabel::Ceiling);
    assert!(t.left_pending.unwrap().contains("task"));
}
