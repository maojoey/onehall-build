// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/peer/tests.rs
use super::*;
use onehall_store::testing::fresh_in_memory_db;
use std::sync::Arc;

struct World {
    db: DatabaseConnection,
    branch: String,
    secret: String,
    verified: pull::VerifiedBranch,
    service: PeerService,
}

async fn world() -> World {
    let db = fresh_in_memory_db().await.conn.clone();
    let branch = uuid::Uuid::new_v4().to_string();
    let connection = crate::remote::service::create(
        &db,
        "Branch",
        "http://127.0.0.1:1",
        "token",
        &[],
    )
    .await
    .unwrap();
    db.execute(sql(
        "INSERT INTO hall_branch(id,name,connection_id) VALUES(?,'Intel Mac',?)",
        vec![branch.clone().into(), connection.id.into()],
    ))
    .await
    .unwrap();
    let credential = pull::create_credential(&db, &branch).await.unwrap();
    let verified = pull::authenticate(&db, &branch, &credential.secret)
        .await
        .unwrap();
    World {
        service: PeerService::with_wait(db.clone(), Duration::from_millis(900)),
        db,
        branch,
        secret: credential.secret.clone(),
        verified,
    }
}

async fn open(w: &World, conversation: i32) {
    set_enabled(&w.db, true).await.unwrap();
    allow_session(&w.db, conversation, true).await.unwrap();
}

/// A branch that answers whatever it takes with `answer`.
fn answering(w: &World, answer: Value) -> tokio::task::JoinHandle<()> {
    let db = w.db.clone();
    let (branch, secret) = (w.branch.clone(), w.secret.clone());
    tokio::spawn(async move {
        let verified = pull::authenticate(&db, &branch, &secret).await.unwrap();
        for _ in 0..40 {
            if let Some(claim) = pull::claim(&db, &verified, "receiver").await.unwrap() {
                pull::reply(&db, &verified, &claim.item_id, &claim.delivery_token, &answer, false)
                    .await
                    .unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
}

fn start(branch: &str, client: &str) -> PeerRequest {
    PeerRequest::StartSession {
        branch: branch.into(),
        workspace: "notes".into(),
        text: "Summarize".into(),
        client_id: client.into(),
        title: None,
    }
}

async fn queued(w: &World) -> i64 {
    w.db.query_one(sql("SELECT COUNT(*) AS n FROM hall_pull_item", vec![]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap()
}

#[tokio::test]
async fn nothing_is_sent_until_both_switches_are_on() {
    let w = world().await;
    let off = w.service.call(Some(5), start("Intel Mac", "k1")).await.unwrap_err();
    assert!(off.message.contains("switched off"));
    // The machine switch alone is not enough: this session must be named.
    set_enabled(&w.db, true).await.unwrap();
    assert!(w.service.call(Some(5), start("Intel Mac", "k1")).await.is_err());
    assert!(w.service.call(None, start("Intel Mac", "k1")).await.is_err());
    allow_session(&w.db, 5, true).await.unwrap();
    allow_session(&w.db, 5, false).await.unwrap();
    assert!(w.service.call(Some(5), start("Intel Mac", "k1")).await.is_err());
    assert_eq!(queued(&w).await, 0);
    // Turning the machine switch off stops a session that was allowed.
    open(&w, 5).await;
    set_enabled(&w.db, false).await.unwrap();
    assert!(w.service.call(Some(5), start("Intel Mac", "k1")).await.is_err());
    assert_eq!(queued(&w).await, 0);
}

#[tokio::test]
async fn a_branch_that_answers_gets_its_answer_back() {
    let w = world().await;
    open(&w, 5).await;
    let branch = answering(&w, json!({"sessionId":"s1","status":"awaiting_confirmation"}));
    let got = w.service.call(Some(5), start("intel mac", "k1")).await.unwrap();
    branch.await.unwrap();
    assert_eq!(got["sessionId"], "s1");
    assert!(got["requestId"].as_str().is_some());
}

#[tokio::test]
async fn a_branch_that_says_no_is_reported_with_its_reason() {
    let w = world().await;
    open(&w, 5).await;
    let db = w.db.clone();
    let (id, secret) = (w.branch.clone(), w.secret.clone());
    let branch = tokio::spawn(async move {
        let verified = pull::authenticate(&db, &id, &secret).await.unwrap();
        loop {
            if let Some(c) = pull::claim(&db, &verified, "receiver").await.unwrap() {
                pull::reply(&db, &verified, &c.item_id, &c.delivery_token,
                    &json!({"message":"Workspace is not in the intake rule"}), true)
                    .await.unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let refused = w.service.call(Some(5), start(&w.branch, "k1")).await.unwrap_err();
    branch.await.unwrap();
    assert!(refused.message.contains("not in the intake rule"));
}

#[tokio::test]
async fn an_unanswered_request_comes_back_as_something_to_ask_about_later() {
    let w = world().await;
    open(&w, 5).await;
    open(&w, 6).await;
    let pending = w.service.call(Some(5), start("Intel Mac", "k1")).await.unwrap();
    assert_eq!(pending["pending"], true);
    let id = pending["requestId"].as_str().unwrap().to_owned();
    // The same key is the same request; nothing is queued twice.
    let again = w.service.call(Some(5), start("Intel Mac", "k1")).await.unwrap();
    assert_eq!(again["requestId"], id.as_str());
    assert_eq!(queued(&w).await, 1);
    // Another session's identical key is its own request.
    w.service.call(Some(6), start("Intel Mac", "k1")).await.unwrap();
    assert_eq!(queued(&w).await, 2);
    // Only the session that made a request can ask about it.
    let other = w
        .service
        .call(Some(6), PeerRequest::RequestStatus { request_id: id.clone() })
        .await
        .unwrap_err();
    assert!(other.message.contains("Unknown"));
    let own = w
        .service
        .call(Some(5), PeerRequest::RequestStatus { request_id: id.clone() })
        .await
        .unwrap();
    assert_eq!(own["pending"], true);
    // Once the branch answers, asking again returns the answer.
    let branch = answering(&w, json!({"sessionId":"s9","status":"accepted"}));
    let done = w
        .service
        .call(Some(5), PeerRequest::RequestStatus { request_id: id })
        .await
        .unwrap();
    branch.await.unwrap();
    assert_eq!(done["sessionId"], "s9");
}

#[tokio::test]
async fn branches_are_found_by_name_or_id_and_online_means_asking_now() {
    let w = world().await;
    open(&w, 5).await;
    let before = w.service.call(Some(5), PeerRequest::ListBranches {}).await.unwrap();
    assert_eq!(before["branches"][0]["name"], "Intel Mac");
    assert_eq!(before["branches"][0]["online"], false);
    // Asking for work takes the lease.
    assert!(pull::claim(&w.db, &w.verified, "receiver").await.unwrap().is_none());
    let after = w.service.call(Some(5), PeerRequest::ListBranches {}).await.unwrap();
    assert_eq!(after["branches"][0]["online"], true);
    let missing = w.service.call(Some(5), start("Nowhere", "k1")).await.unwrap_err();
    assert!(missing.message.contains("No such branch"));
    // A disabled branch is not offered.
    w.db.execute(sql("UPDATE hall_branch SET enabled=0", vec![])).await.unwrap();
    assert!(w.service.call(Some(5), start(&w.branch, "k2")).await.is_err());
}

#[tokio::test]
async fn bad_keys_and_arguments_are_refused_before_anything_is_queued() {
    let w = world().await;
    open(&w, 5).await;
    for key in ["", "has space", &"x".repeat(81)] {
        assert!(w.service.call(Some(5), start("Intel Mac", key)).await.is_err(), "{key:?}");
    }
    assert_eq!(queued(&w).await, 0);
    assert!(input("peer_start_session", json!({"branch":"b","workspace":"w","text":"t","clientId":"k","command":"rm"})).is_err());
    assert!(input("peer_read_session", json!({"branch":"b","sessionId":"s","action":"peer_stop_session"})).is_err());
    assert!(input("hall_assign", json!({})).is_err());
    let ok = input("peer_read_session", json!({"branch":"b","sessionId":"s"})).unwrap();
    assert_eq!(ok["action"], "peer_read_session");
    // Borrowing the owner's sessions is asked for on listing; it is not a way
    // to start, send or stop anything.
    assert!(input("peer_list_sessions", json!({"branch":"b","includeOwner":true})).is_ok());
    assert!(input("peer_list_sessions", json!({"branch":"b","includeOwner":"yes"})).is_err());
    assert!(input("peer_stop_session", json!({"branch":"b","sessionId":"owner:1","clientId":"k","includeOwner":true})).is_err());
}

#[test]
fn the_tool_list_matches_the_tool_names_and_takes_no_extra_fields() {
    let schemas = schemas();
    assert_eq!(schemas.len(), TOOLS.len());
    for schema in &schemas {
        let name = schema["name"].as_str().unwrap();
        assert!(peer_tool(name));
        assert!(!crate::team::mcp::member_tool(name) && !crate::team::mcp::pm_tool(name));
        assert_eq!(schema["inputSchema"]["additionalProperties"], false);
    }
    let _ = Arc::new(());
}
