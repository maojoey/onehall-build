#![cfg(unix)] // uses `sleep`, `ps` and kill(2); the Windows tree is checked live in P7 step D
//! ExecRuntime end to end against a fake ACP adapter (a node script installed
//! as the managed codex adapter): the whole path of a team task - register,
//! snapshot, review, approve, dispatch - with the real Controller, real
//! process groups and a real database, and no model.
//!
//! Four endings: finished, cancelled, waiting for the owner, timed out.
//! After each, no process of the run may remain.
use onehall_core::{
    api::{authenticated, AppState},
    tasks::runtime::{admission::Gate, Controller},
};
use onehall_exec::adapters::{cli::AdapterKind, store};
use onehall_exec::runtime::ExecRuntime;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};

const AGENT: &str = r#"
const readline = require('readline');
const cp = require('child_process');
const fs = require('fs');
const rl = readline.createInterface({ input: process.stdin });
let pending = null, scenario = '';
const send = (o) => process.stdout.write(JSON.stringify(o) + '\n');
const reply = (m, result) => send({ jsonrpc: '2.0', id: m.id, result });
const sleeper = () => {
  const c = cp.spawn('sleep', ['600'], { stdio: 'ignore' });
  fs.writeFileSync('sleeper.pid', String(c.pid));
};
rl.on('line', (line) => {
  const m = JSON.parse(line);
  if (m.method === 'initialize') return reply(m, { protocolVersion: 1, agentCapabilities: {} });
  if (m.method === 'session/new') return reply(m, { sessionId: 'fake-1', modes: { currentModeId: 'default',
    availableModes: [{ id: 'default' }, { id: 'agent-full-access' }, { id: 'bypassPermissions' }, { id: 'workspace-write' }] } });
  if (m.method === 'session/set_mode') return reply(m, {});
  if (m.method === 'session/cancel') {
    if (scenario === 'cancel' && pending) { reply(pending, { stopReason: 'cancelled' }); pending = null; }
    return; // scenario "hang" ignores a polite cancel
  }
  if (m.id === 900) { // the answer to our question
    send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: 'fake-1', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'asked' } } } });
    reply(pending, { stopReason: 'end_turn' }); pending = null; return;
  }
  if (m.method === 'session/prompt') {
    const text = JSON.stringify(m.params);
    scenario = ['finish', 'cancel', 'owner', 'hang'].find((s) => text.includes('SCENARIO:' + s)) || 'finish';
    pending = m;
    if (scenario === 'finish') {
      send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: 'fake-1', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'fake done' } } } });
      reply(m, { stopReason: 'end_turn' }); pending = null;
    } else if (scenario === 'owner') {
      send({ jsonrpc: '2.0', id: 900, method: 'elicitation/create', params: { mode: 'form', message: 'Which one?', requestedSchema: {} } });
    } else { sleeper(); }
  }
});
"#;

fn have_node() -> bool {
    std::process::Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn install_fake_adapter(data_dir: &Path) {
    let root = store::default_root(data_dir);
    let pkg = root
        .join("codex-acp")
        .join("9.9.9")
        .join("node_modules")
        .join("@agentclientprotocol")
        .join("codex-acp");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("package.json"), r#"{"name":"codex-acp","version":"9.9.9","bin":"index.js"}"#).unwrap();
    std::fs::write(pkg.join("index.js"), AGENT).unwrap();
    let cli = pkg.parent().unwrap().parent().unwrap().join("@openai").join("codex");
    std::fs::create_dir_all(cli.join("bin")).unwrap();
    std::fs::write(cli.join("package.json"), r#"{"name":"@openai/codex","version":"0.0.1"}"#).unwrap();
    std::fs::write(cli.join("bin").join("codex.js"), "").unwrap();
    store::activate(&root, AdapterKind::Codex, "9.9.9").unwrap();
}

struct Rig {
    server: axum_test::TestServer,
    control: Arc<Controller>,
    work: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

const AUTH: &str = "Bearer fake-agent-test";

async fn rig(timeout: Option<Duration>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    install_fake_adapter(&data);
    let db = onehall_store::Database::open(&data).await.unwrap();
    let gate = Arc::new(Gate::default());
    let mut runtime = ExecRuntime::new(db.conn.clone(), data.clone(), gate.clone(), None);
    if let Some(t) = timeout {
        runtime = runtime.with_default_timeout(t);
    }
    let control = Controller::new(db.conn.clone(), runtime.clone(), gate, runtime).unwrap();
    control.spawn_background();
    let state = Arc::new(AppState::new(db, data).with_control(Some(control.clone())));
    let server = axum_test::TestServer::new(authenticated(state, "fake-agent-test".into())).unwrap();
    Rig { server, control, work, _dir: dir }
}

async fn post(rig: &Rig, cmd: &str, body: Value) -> Value {
    let r = rig
        .server
        .post(&format!("/api/{cmd}"))
        .add_header("authorization", AUTH)
        .json(&body)
        .await;
    assert_eq!(r.status_code(), 200, "{cmd}: {}", r.text());
    r.json()
}

/// A member on the fake codex adapter and an approved, queued task for it.
async fn queued_task(rig: &Rig, scenario: &str) -> (String, i64) {
    let cwd = std::fs::canonicalize(&rig.work).unwrap();
    let m = post(rig, "hall_register_member", json!({"draft":{"name":"fake","role":"tester","cwd":cwd,"engine":"codex"}})).await;
    let id = m["memberId"].as_str().unwrap().to_owned();
    post(rig, "hall_set_member_enabled", json!({"memberId":id,"enabled":true})).await;
    let list = post(rig, "hall_list_members", json!({})).await;
    let m = list.as_array().unwrap().iter().find(|x| x["memberId"] == id.as_str()).unwrap().clone();
    let obs = post(rig, "hall_preview_member_config", json!({"memberId":id,"expectedRevision":m["revision"]})).await;
    let cand = post(rig, "hall_preview_member_execution", json!({"memberId":id,"expectedRevision":m["revision"],"expectedCheckVersion":obs["checkVersion"]})).await;
    assert_eq!(cand["valid"], true, "{cand}");
    let snap = post(rig, "hall_save_member_snapshot", json!({"memberId":id,"expectedRevision":m["revision"],
        "expectedCheckVersion":cand["checkVersion"],"expectedSnapshotVersion":cand["summary"]["snapshotVersion"]})).await;
    let t = post(rig, "hall_create_task", json!({"draft":{"submissionId":uuid::Uuid::new_v4().to_string(),"memberId":id,
        "snapshotId":snap["snapshotId"],"projectId":null,"purpose":"work","title":"fake run",
        "description":format!("SCENARIO:{scenario}")}})).await;
    let task = t["taskId"].as_str().unwrap().to_owned();
    let plan = post(rig, "hall_review_task", json!({"taskId":task})).await;
    post(rig, "hall_approve_task", json!({"approval":{"taskId":task,"expectedRevision":1,"planHash":plan["planHash"],"submissionId":uuid::Uuid::new_v4().to_string()}})).await;
    let d = post(rig, "hall_get_task", json!({"taskId":task})).await;
    (task, d["revision"].as_i64().unwrap())
}

async fn refresh(rig: &Rig, task: &str) -> Value {
    serde_json::to_value(rig.control.refresh(task.to_owned()).await.unwrap()).unwrap()
}

async fn until_done(rig: &Rig, task: &str, secs: u64) -> Value {
    for _ in 0..secs * 10 {
        let d = refresh(rig, task).await;
        if matches!(d["status"].as_str(), Some("succeeded" | "failed" | "cancelled")) {
            return d;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("task did not end: {}", refresh(rig, task).await["status"]);
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn sleeper_pid(rig: &Rig) -> i32 {
    let file = rig.work.join("sleeper.pid");
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&file) {
            if let Ok(pid) = t.trim().parse() {
                return pid;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the fake agent never started its sleeper");
}

async fn gone(pid: i32) -> bool {
    for _ in 0..50 {
        // A killed child may sit as a zombie until its parent reaps it.
        let state = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&state.stdout);
        if !alive(pid) || stat.trim().is_empty() || stat.trim().starts_with('Z') {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn result_of(d: &Value) -> (String, String) {
    let r = &d["results"][0];
    (r["outcome"].as_str().unwrap_or_default().to_owned(), r["body"].as_str().unwrap_or_default().to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_finishes_reports_the_agent_text() {
    if !have_node() {
        return;
    }
    let rig = rig(None).await;
    let (task, rev) = queued_task(&rig, "finish").await;
    rig.control.dispatch(task.clone(), rev).await.unwrap();
    let d = until_done(&rig, &task, 30).await;
    assert_eq!(d["status"], "succeeded", "{d}");
    let (outcome, body) = result_of(&d);
    assert_eq!(outcome, "succeeded");
    assert!(body.contains("fake done"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_running_task_ends_it_and_leaves_no_process() {
    if !have_node() {
        return;
    }
    let rig = rig(None).await;
    let (task, rev) = queued_task(&rig, "cancel").await;
    rig.control.dispatch(task.clone(), rev).await.unwrap();
    let pid = sleeper_pid(&rig).await;
    assert!(alive(pid));
    let d = refresh(&rig, &task).await;
    rig.control.cancel(task.clone(), d["revision"].as_i64().unwrap()).await.unwrap();
    let d = until_done(&rig, &task, 30).await;
    assert_eq!(d["status"], "cancelled", "{d}");
    assert!(gone(pid).await, "the sleeper outlived the cancelled run");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_nobody_can_answer_ends_as_waiting_for_the_owner() {
    if !have_node() {
        return;
    }
    let rig = rig(None).await;
    let (task, rev) = queued_task(&rig, "owner").await;
    rig.control.dispatch(task.clone(), rev).await.unwrap();
    let d = until_done(&rig, &task, 30).await;
    assert_eq!(d["status"], "failed", "{d}");
    let (_, body) = result_of(&d);
    assert!(body.starts_with(onehall_core::tasks::runtime::RESULT_NEEDS_OWNER), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_over_its_total_time_is_stopped_whole_marked_timed_out_and_not_retried() {
    if !have_node() {
        return;
    }
    let rig = rig(Some(Duration::from_secs(2))).await;
    let (task, rev) = queued_task(&rig, "hang").await;
    rig.control.dispatch(task.clone(), rev).await.unwrap();
    let pid = sleeper_pid(&rig).await;
    assert!(alive(pid));
    let d = until_done(&rig, &task, 30).await;
    assert_eq!(d["status"], "failed", "{d}");
    let (outcome, body) = result_of(&d);
    assert_eq!(outcome, "failed");
    assert!(body.starts_with(onehall_core::tasks::runtime::RESULT_TIMED_OUT), "{body}");
    assert!(gone(pid).await, "the sleeper outlived the timed-out run");
    // Not started again by itself.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let again = refresh(&rig, &task).await;
    assert_eq!(again["status"], "failed");
    assert_eq!(again["attempts"].as_array().map(Vec::len), Some(1), "{again}");
}
