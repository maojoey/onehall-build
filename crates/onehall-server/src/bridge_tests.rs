//! The Codeg side of `/mcp-api`: the bridge token that `onehall codeg
//! register` writes, who it makes the caller, and what it may not do.
use super::*;
use async_trait::async_trait;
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
