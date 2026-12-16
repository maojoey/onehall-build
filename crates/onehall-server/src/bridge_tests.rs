//! The Codeg side of `/mcp-api`: the bridge token that `onehall codeg
//! register` writes, who it makes the caller, and what it may not do.
use super::*;
use async_trait::async_trait;
use onehall_core::cross::store;
use onehall_core::cross::runner::{RunState, Runner};
use onehall_core::error::HallError;
use serde_json::{json, Value};

struct Idle;
#[async_trait]
impl Runner for Idle {
    async fn head(&self) -> Result<Option<String>, HallError> {
        Ok(Some("head".into()))
    }
    async fn start(&self, _: &str, _: &str, _: &str, _: &str) -> Result<String, HallError> {
        Ok("task".into())
    }
    async fn state(&self, _: &str) -> Result<RunState, HallError> {
        Ok(RunState::Running)
    }
    async fn cancel(&self, _: &str) -> Result<(), HallError> {
        Ok(())
    }
    async fn steer(&self, _: &str, _: &str) -> Result<bool, HallError> {
        Ok(false)
    }
}

const OWNER: &str = "owner-token";

struct World {
    url: String,
    data: tempfile::TempDir,
    http: reqwest::Client,
}

async fn world() -> World {
    let data = tempfile::tempdir().unwrap();
    let db = onehall_store::testing::fresh_in_memory_db().await.conn;
    store::set_identity(&db, "hq", "hq").await.unwrap();
    let hub = hub::Hub::new(db.clone());
    let engine = Engine::new(db.clone(), Arc::new(Idle), hub.clone(), data.path().to_path_buf());
    hub.attach(engine.clone());
    let cross = Arc::new(cross_api::Cross { hub, engine, db, tokens: Arc::new(cross_api::RunTokens::default()), data_dir: data.path().to_path_buf(), codeg: None, control: None });
    let app = cross_api::routes(cross, OWNER.into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World { url, data, http: reqwest::Client::new() }
}

impl World {
    async fn post(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let res = self.http.post(format!("{}{path}", self.url)).bearer_auth(token).json(&body).send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn without_a_bridge_token_nothing_from_codeg_gets_in() {
    let w = world().await;
    assert_eq!(w.post("/mcp-api/list_halls", "anything", json!({})).await.0, 401);
    // The owner token is not a run token either.
    assert_eq!(w.post("/mcp-api/list_halls", OWNER, json!({})).await.0, 401);
}

#[tokio::test]
async fn the_bridge_token_is_the_codeg_caller_and_only_sees_its_own_requests() {
    let w = world().await;
    let token = onehall_core::codeg::bridge_token(w.data.path()).unwrap();
    assert_eq!(w.post("/mcp-api/list_halls", &token, json!({})).await.0, 200);
    assert_eq!(w.post("/mcp-api/list_members", &token, json!({})).await.0, 200);

    // A send from Codeg is stamped "codeg".
    let (code, sent) = w.post("/mcp-api/dispatch", &token, json!({"title": "t", "body": "b", "requestId": "from-codeg"})).await;
    assert_eq!(code, 200, "{sent}");
    assert_eq!(sent["originMember"], "codeg");
    assert_eq!(w.post("/mcp-api/status", &token, json!({"requestId": "from-codeg"})).await.0, 200);
    assert_eq!(w.post("/mcp-api/cancel", &token, json!({"requestId": "from-codeg"})).await.0, 200);

    // What the owner sent is not Codeg's to look at or stop.
    let (code, _) = w.post("/cross/dispatch", OWNER, json!({"title": "t", "body": "b", "requestId": "from-owner"})).await;
    assert_eq!(code, 200);
    assert_eq!(w.post("/mcp-api/status", &token, json!({"requestId": "from-owner"})).await.0, 403);
    assert_eq!(w.post("/mcp-api/cancel", &token, json!({"requestId": "from-owner"})).await.0, 403);

    // No files (nothing to read them from) and no reply (nothing to reply to).
    let (code, _) = w.post("/mcp-api/dispatch", &token, json!({"title": "t", "body": "b", "files": ["a.txt"]})).await;
    assert_eq!(code, 400);
    assert_ne!(w.post("/mcp-api/reply", &token, json!({"text": "x"})).await.0, 200);
    // The bridge token never opens the owner API.
    assert_eq!(w.post("/cross/queue", &token, json!({})).await.0, 401);
}

#[tokio::test]
async fn unregistering_takes_effect_at_once() {
    let w = world().await;
    let token = onehall_core::codeg::bridge_token(w.data.path()).unwrap();
    assert_eq!(w.post("/mcp-api/list_halls", &token, json!({})).await.0, 200);
    onehall_core::codeg::revoke_bridge_token(w.data.path()).unwrap();
    assert_eq!(w.post("/mcp-api/list_halls", &token, json!({})).await.0, 401);
}

#[tokio::test]
async fn open_in_codeg_answers_even_when_this_hall_has_no_codeg() {
    let w = world().await;
    let (code, body) = w.post("/cross/codeg_session", OWNER, json!({"agent": "claude_code", "sessionId": "ae07706d-d241"})).await;
    assert_eq!(code, 200);
    assert_eq!(body["state"], "not_configured");
    assert_eq!(body["deepLink"], "codeg://session/ae07706d-d241");
    assert!(body["webPath"].is_null());
    let (_, bad) = w.post("/cross/codeg_session", OWNER, json!({"agent": "codex", "sessionId": "a/b"})).await;
    assert_eq!(bad["state"], "bad_session_id");
    assert_eq!(w.post("/cross/codeg_session", "nope", json!({})).await.0, 401);
}

#[tokio::test]
async fn handling_an_interrupted_run_is_an_owner_operation() {
    let w = world().await;
    let token = onehall_core::codeg::bridge_token(w.data.path()).unwrap();
    // Not for the bridge token, nor for nobody.
    assert_eq!(w.post("/cross/orphans", &token, json!({})).await.0, 401);
    assert_eq!(w.post("/cross/resolve_orphan", &token, json!({"taskId": "x"})).await.0, 401);
    // For the owner: nothing waiting; and a hall without tasks answers "not found", not a crash.
    let (code, body) = w.post("/cross/orphans", OWNER, json!({})).await;
    assert_eq!((code, body), (200, json!([])));
    assert_eq!(w.post("/cross/resolve_orphan", OWNER, json!({"taskId": "x"})).await.0, 404);
}

#[tokio::test]
async fn a_headquarters_invites_a_branch_rotates_its_code_and_removes_it() {
    let w = world().await;
    assert_eq!(w.post("/cross/invite", "nope", json!({"name": "mac", "url": "http://192.0.2.7:47700"})).await.0, 401);
    let (code, a) = w.post("/cross/invite", OWNER, json!({"name": "mac", "url": "http://192.0.2.7:47700"})).await;
    assert_eq!(code, 200, "{a}");
    let first = onehall_core::cross::join::decode(a["code"].as_str().unwrap()).unwrap();
    assert_eq!((first.hq.as_str(), first.name.as_str(), first.url.as_str()), ("hq", "mac", "ws://192.0.2.7:47700/relay/ws"));
    // The branch may send work here at tier all.
    let (_, grants) = w.post("/cross/grants", OWNER, json!({})).await;
    assert!(grants.as_array().unwrap().iter().any(|g| g["originHall"] == "mac" && g["tier"] == "all"));
    // A second invite for the same name gives a new secret and the same id.
    let (_, b) = w.post("/cross/invite", OWNER, json!({"name": "mac", "url": "http://192.0.2.7:47700"})).await;
    let second = onehall_core::cross::join::decode(b["code"].as_str().unwrap()).unwrap();
    assert_eq!(first.hall_id, second.hall_id);
    assert_ne!(first.secret, second.secret);
    // A bad address is refused; a headquarters cannot join another.
    assert_ne!(w.post("/cross/invite", OWNER, json!({"name": "x", "url": "ftp://nope"})).await.0, 200);
    assert_ne!(w.post("/cross/join", OWNER, json!({"code": b["code"]})).await.0, 200);
    // Removing it leaves no peer.
    assert_eq!(w.post("/cross/remove_peer", OWNER, json!({"hallId": first.hall_id})).await.0, 200);
    let (_, peers) = w.post("/cross/peers", OWNER, json!({})).await;
    assert_eq!(peers, json!([]));
}

#[tokio::test]
async fn a_branch_joins_from_a_code_and_grants_the_headquarters() {
    let w = world().await; // identity is replaced below by a branch world
    let _ = w;
    let data = tempfile::tempdir().unwrap();
    let db = onehall_store::testing::fresh_in_memory_db().await.conn;
    store::set_identity(&db, "mac", "branch").await.unwrap();
    let hub = hub::Hub::new(db.clone());
    let engine = Engine::new(db.clone(), Arc::new(Idle), hub.clone(), data.path().to_path_buf());
    hub.attach(engine.clone());
    let cross = Arc::new(cross_api::Cross { hub, engine, db, tokens: Arc::new(cross_api::RunTokens::default()), data_dir: data.path().to_path_buf(), codeg: None, control: None });
    let app = cross_api::routes(cross, OWNER.into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let br = World { url, data, http: reqwest::Client::new() };
    let code = onehall_core::cross::join::encode(&onehall_core::cross::join::JoinCode {
        v: 1,
        url: "ws://192.0.2.7:47700/relay/ws".into(),
        hq: "总堂".into(),
        name: "win".into(),
        hall_id: "id-9".into(),
        secret: "s".into(),
    });
    assert_ne!(br.post("/cross/join", OWNER, json!({"code": "oh1.nonsense"})).await.0, 200);
    let (status, r) = br.post("/cross/join", OWNER, json!({"code": code})).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r, json!({"hq": "总堂", "name": "win"}));
    let (_, link) = br.post("/cross/link", OWNER, json!({})).await;
    assert_eq!(link["hallId"], "id-9");
    let (_, id) = br.post("/cross/identity", OWNER, json!({})).await;
    assert_eq!(id["name"], "win");
    let (_, grants) = br.post("/cross/grants", OWNER, json!({})).await;
    assert!(grants.as_array().unwrap().iter().any(|g| g["originHall"] == "总堂" && g["tier"] == "all"));
}

#[tokio::test]
async fn a_restart_flag_does_not_undo_a_joined_name() {
    let db = onehall_store::Database::open_memory().await.unwrap().conn;
    crate::cross_api::startup_identity(&db, "host-box", "branch").await.unwrap();
    store::set_identity(&db, "mac", "branch").await.unwrap();
    crate::cross_api::startup_identity(&db, "host-box", "branch").await.unwrap();
    assert_eq!(store::identity(&db).await.unwrap().unwrap().name, "mac");
}

#[tokio::test]
async fn dispatch_origin_is_saved_with_the_receipt_and_the_receiver_lookup_is_scoped() {
    let w = world().await;
    let token = onehall_core::codeg::bridge_token(w.data.path()).unwrap();
    let response = w.http.post(format!("{}/mcp-api/dispatch", w.url)).bearer_auth(&token)
        .header("x-onehall-origin-session", "external-session-one")
        .json(&json!({"requestId":"trace-one","title":"trace","body":"test receipt","originSession":"ignored"}))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    let repeated = w.http.post(format!("{}/mcp-api/dispatch", w.url)).bearer_auth(&token)
        .header("x-onehall-origin-session", "another-session")
        .json(&json!({"requestId":"trace-one","title":"retry","body":"retry"}))
        .send().await.unwrap();
    assert_eq!(repeated.status(), 200);
    let (_, receipt) = w.post("/cross/status", OWNER, json!({"requestId":"trace-one"})).await;
    assert_eq!(receipt["originSession"], "external-session-one");
    let lookup = json!({"requestId":"trace-one","originHall":"hq"});
    assert_eq!(w.post("/cross/received_trace", &token, lookup.clone()).await.0, 401);
    assert_eq!(w.post("/cross/received_trace", OWNER, json!({"requestId":"trace-one","originHall":"other"})).await.0, 404);
    let (code, trace) = w.post("/cross/received_trace", OWNER, lookup).await;
    assert_eq!(code, 200, "{trace}");
    assert!(trace["attempts"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn software_management_is_owner_only() {
    let w = world().await;
    let token = onehall_core::codeg::bridge_token(w.data.path()).unwrap();
    for op in ["software_versions", "acp_update", "acp_update_status", "release_plan", "release_start", "release_status", "release_step", "release_node"] {
        assert_eq!(w.post(&format!("/cross/{op}"), &token, json!({})).await.0, 401);
        assert_ne!(w.post(&format!("/mcp-api/{op}"), &token, json!({})).await.0, 200);
    }
    assert_eq!(w.post("/cross/acp_update_status", OWNER, json!({})).await, (200, Value::Null));
}
