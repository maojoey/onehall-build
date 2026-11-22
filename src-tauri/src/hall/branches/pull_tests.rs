use super::pull::{self, Operation, ReadSession, SendMessage, StartSession, StopSession};
use chrono::{Duration, Utc};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use sea_orm_migration::{MigrationTrait, SchemaManager};
use serde_json::json;

fn sql(q: &str, v: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, q, v)
}

async fn database() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("CREATE TABLE remote_workspace_connection(id INTEGER PRIMARY KEY,base_url TEXT)")
        .await
        .unwrap();
    let manager = SchemaManager::new(&db);
    for migration in [
        Box::new(super::migration::Migration) as Box<dyn MigrationTrait>,
        Box::new(super::trust_migration::Migration),
        Box::new(super::pull_migration::Migration),
    ] {
        migration.up(&manager).await.unwrap();
    }
    db
}

async fn branch(db: &DatabaseConnection) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    // Every branch owns one connection row.
    db.execute(sql(
        "INSERT INTO remote_workspace_connection(base_url) VALUES('http://127.0.0.1:1')",
        vec![],
    ))
    .await
    .unwrap();
    db.execute(sql(
        "INSERT INTO hall_branch(id,name,connection_id) \
         VALUES(?,'Fixture',(SELECT MAX(id) FROM remote_workspace_connection))",
        vec![id.clone().into()],
    ))
    .await
    .unwrap();
    id
}

fn start(text: &str) -> Operation {
    Operation::StartSession(StartSession {
        workspace: "notes".into(),
        text: text.into(),
        title: None,
        fork_from: None,
    })
}

struct Setup {
    db: DatabaseConnection,
    branch: String,
    verified: pull::VerifiedBranch,
}
async fn setup() -> Setup {
    let db = database().await;
    let branch = branch(&db).await;
    let credential = pull::create_credential(&db, &branch).await.unwrap();
    let verified = pull::authenticate(&db, &branch, &credential.secret)
        .await
        .unwrap();
    Setup {
        db,
        branch,
        verified,
    }
}

#[tokio::test]
async fn the_same_client_id_is_idempotent_and_changed_content_conflicts() {
    let s = setup().await;
    let first = pull::enqueue(&s.db, &s.branch, "c1", start("Summarize")).await.unwrap();
    let again = pull::enqueue(&s.db, &s.branch, "c1", start("Summarize")).await.unwrap();
    assert_eq!(first.item_id, again.item_id);
    assert!(pull::enqueue(&s.db, &s.branch, "c1", start("Something else"))
        .await
        .is_err());
    assert_eq!(first.status, "queued");
}

#[tokio::test]
async fn a_claim_is_handed_out_once_in_order() {
    let s = setup().await;
    let a = pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let b = pull::enqueue(&s.db, &s.branch, "c2", start("two")).await.unwrap();
    let first = pull::claim(&s.db, &s.verified, "r1").await.unwrap().unwrap();
    let second = pull::claim(&s.db, &s.verified, "r1").await.unwrap().unwrap();
    assert_eq!(first.item_id, a.item_id);
    assert_eq!(second.item_id, b.item_id);
    assert!(pull::claim(&s.db, &s.verified, "r1").await.unwrap().is_none());
    assert_eq!(pull::item(&s.db, &s.branch, &a.item_id).await.unwrap().status, "claimed");
}

#[tokio::test]
async fn only_one_receiver_holds_the_queue_until_its_lease_runs_out() {
    let s = setup().await;
    pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    let now = Utc::now();
    assert!(pull::claim_at(&s.db, &s.verified, "r1", now)
        .await
        .unwrap()
        .is_some());
    // A second process asking inside the lease is refused, and gets nothing.
    pull::enqueue(&s.db, &s.branch, "c2", start("two")).await.unwrap();
    assert!(pull::claim_at(&s.db, &s.verified, "r2", now + Duration::seconds(30))
        .await
        .is_err());
    // After the lease the other receiver takes over.
    let later = now + Duration::seconds(pull::LEASE_SECONDS + 1);
    assert!(pull::claim_at(&s.db, &s.verified, "r2", later).await.unwrap().is_some());
    assert!(pull::claim_at(&s.db, &s.verified, "r1", later + Duration::seconds(1))
        .await
        .is_err());
}

#[tokio::test]
async fn only_the_token_holder_answers_and_a_repeat_is_harmless() {
    let s = setup().await;
    let queued = pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    let claim = pull::claim(&s.db, &s.verified, "r1").await.unwrap().unwrap();
    let ok = json!({"sessionId": "t1", "status": "accepted"});
    assert!(pull::reply(&s.db, &s.verified, &queued.item_id, "wrong-token", &ok, false)
        .await
        .is_err());
    let done = pull::reply(&s.db, &s.verified, &queued.item_id, &claim.delivery_token, &ok, false)
        .await
        .unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(done.result(), Some(ok.clone()));
    // The same answer again is accepted; a different one is a conflict.
    pull::reply(&s.db, &s.verified, &queued.item_id, &claim.delivery_token, &ok, false)
        .await
        .unwrap();
    assert!(pull::reply(
        &s.db,
        &s.verified,
        &queued.item_id,
        &claim.delivery_token,
        &json!({"other": 1}),
        false
    )
    .await
    .is_err());
}

#[tokio::test]
async fn an_error_answer_marks_the_work_failed() {
    let s = setup().await;
    let queued = pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    let claim = pull::claim(&s.db, &s.verified, "r1").await.unwrap().unwrap();
    let failed = pull::reply(
        &s.db,
        &s.verified,
        &queued.item_id,
        &claim.delivery_token,
        &json!({"message": "no such workspace"}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(failed.status, "failed");
}

#[tokio::test]
async fn work_taken_but_never_answered_is_uncertain_and_never_resent() {
    let s = setup().await;
    let queued = pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    let now = Utc::now();
    let claim = pull::claim_at(&s.db, &s.verified, "r1", now).await.unwrap().unwrap();
    let later = now + Duration::seconds(pull::UNCERTAIN_AFTER_SECONDS + 5);
    // The same receiver comes back after a long sleep: nothing is resent.
    assert!(pull::claim_at(&s.db, &s.verified, "r1", later).await.unwrap().is_none());
    assert_eq!(
        pull::item(&s.db, &s.branch, &queued.item_id).await.unwrap().status,
        "uncertain"
    );
    // A late answer with the real token settles it.
    let late = pull::reply(
        &s.db,
        &s.verified,
        &queued.item_id,
        &claim.delivery_token,
        &json!({"sessionId": "t1"}),
        false,
    )
    .await
    .unwrap();
    assert_eq!(late.status, "done");
}

#[tokio::test]
async fn work_nobody_took_in_an_hour_expires() {
    let s = setup().await;
    let queued = pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.unwrap();
    let later = Utc::now() + Duration::seconds(pull::QUEUED_EXPIRES_SECONDS + 5);
    assert!(pull::claim_at(&s.db, &s.verified, "r1", later).await.unwrap().is_none());
    assert_eq!(
        pull::item(&s.db, &s.branch, &queued.item_id).await.unwrap().status,
        "expired"
    );
}

#[tokio::test]
async fn work_queued_while_the_branch_was_away_is_there_when_it_returns() {
    let s = setup().await;
    for n in 0..3 {
        pull::enqueue(&s.db, &s.branch, &format!("c{n}"), start("later")).await.unwrap();
    }
    let mut taken = 0;
    while pull::claim(&s.db, &s.verified, "r1").await.unwrap().is_some() {
        taken += 1;
    }
    assert_eq!(taken, 3);
}

#[tokio::test]
async fn a_disabled_branch_cannot_pull_or_be_queued_for() {
    let s = setup().await;
    let credential = pull::create_credential(&s.db, &s.branch).await.unwrap();
    s.db.execute(sql(
        "UPDATE hall_branch SET enabled=0 WHERE id=?",
        vec![s.branch.clone().into()],
    ))
    .await
    .unwrap();
    assert!(pull::authenticate(&s.db, &s.branch, &credential.secret).await.is_err());
    assert!(pull::enqueue(&s.db, &s.branch, "c1", start("one")).await.is_err());
}

#[tokio::test]
async fn a_new_credential_ends_the_old_one() {
    let s = setup().await;
    let old = pull::create_credential(&s.db, &s.branch).await.unwrap();
    let new = pull::create_credential(&s.db, &s.branch).await.unwrap();
    assert!(pull::authenticate(&s.db, &s.branch, &old.secret).await.is_err());
    assert!(pull::authenticate(&s.db, &s.branch, &new.secret).await.is_ok());
    // Not a UUID, wrong length and the wrong branch all look the same.
    assert!(pull::authenticate(&s.db, "nope", &new.secret).await.is_err());
    assert!(pull::authenticate(&s.db, &s.branch, "short").await.is_err());
    let other = uuid::Uuid::new_v4().to_string();
    assert!(pull::authenticate(&s.db, &other, &new.secret).await.is_err());
}

#[tokio::test]
async fn the_queue_is_bounded_per_branch() {
    let s = setup().await;
    for n in 0..200 {
        pull::enqueue(&s.db, &s.branch, &format!("c{n}"), start("x")).await.unwrap();
    }
    assert!(pull::enqueue(&s.db, &s.branch, "c200", start("x")).await.is_err());
}

#[test]
fn operations_are_validated_and_unknown_fields_refused() {
    assert!(start("fine").validate().is_ok());
    assert!(start("   ").validate().is_err());
    assert!(start(&"x".repeat(8_001)).validate().is_err());
    assert!(Operation::SendMessage(SendMessage {
        session_id: "t1".into(),
        text: "x".repeat(16_000)
    })
    .validate()
    .is_ok());
    assert!(Operation::SendMessage(SendMessage {
        session_id: "t1".into(),
        text: "x".repeat(16_001)
    })
    .validate()
    .is_err());
    assert!(start("bad\u{0}control").validate().is_err());
    assert!(Operation::StartSession(StartSession {
        workspace: "has space".into(),
        text: "x".into(),
        title: None,
        fork_from: None,
    })
    .validate()
    .is_err());
    assert!(Operation::SendMessage(SendMessage {
        session_id: "t1".into(),
        text: "next".into()
    })
    .validate()
    .is_ok());
    assert!(Operation::ReadSession(ReadSession {
        session_id: "t1".into(),
        limit: Some(101),
        cursor: None
    })
    .validate()
    .is_err());
    assert!(Operation::StopSession(StopSession {
        session_id: "../etc".into()
    })
    .validate()
    .is_err());
    let extra = json!({"operation": "stop_session", "args": {"sessionId": "t1", "tier": "all"}});
    assert!(serde_json::from_value::<Operation>(extra).is_err());
    let good = json!({"operation": "stop_session", "args": {"sessionId": "t1"}});
    assert!(serde_json::from_value::<Operation>(good).is_ok());
}

mod wire {
    use super::*;
    use crate::hall::branches::pull_wire;
    use serde_json::Value;

    async fn served() -> (Setup, axum_test::TestServer, String) {
        let s = setup().await;
        let credential = pull::create_credential(&s.db, &s.branch).await.unwrap();
        let bearer = format!("{}.{}", credential.branch_id, credential.secret);
        let server = axum_test::TestServer::new(pull_wire::routes(s.db.clone())).unwrap();
        (s, server, bearer)
    }

    #[tokio::test]
    async fn a_receive_needs_the_pull_credential() {
        let (s, server, bearer) = served().await;
        let body = json!({"receiverId": "r1"});
        for token in ["", "ordinary-web-token", bearer.split('.').nth(1).unwrap()] {
            server
                .post("/hall-dispatch/v3/receive")
                .authorization_bearer(token)
                .json(&body)
                .await
                .assert_status_unauthorized();
        }
        // Another branch's credential cannot read this branch's queue.
        let other = branch(&s.db).await;
        let theirs = pull::create_credential(&s.db, &other).await.unwrap();
        pull::enqueue(&s.db, &s.branch, "c1", start("mine")).await.unwrap();
        let got = server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(format!("{}.{}", theirs.branch_id, theirs.secret))
            .json(&body)
            .await;
        got.assert_status_ok();
        assert!(got.json::<Value>()["item"].is_null());
        server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r1", "extra": 1}))
            .await
            .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn receive_then_reply_round_trips_and_an_idle_ask_returns_empty() {
        let (s, server, bearer) = served().await;
        let idle = server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r1"}))
            .await;
        idle.assert_status_ok();
        assert!(idle.json::<Value>()["item"].is_null());
        pull::enqueue(&s.db, &s.branch, "c1", start("do it")).await.unwrap();
        let got = server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r1", "waitSeconds": 3}))
            .await
            .json::<Value>();
        let item = &got["item"];
        assert_eq!(item["operation"], "start_session");
        assert_eq!(item["args"]["workspace"], "notes");
        let reply = json!({
            "itemId": item["itemId"], "deliveryToken": item["deliveryToken"],
            "result": {"sessionId": "t1"}, "isError": false
        });
        let answered = server
            .post("/hall-dispatch/v3/reply")
            .authorization_bearer(&bearer)
            .json(&reply)
            .await;
        answered.assert_status_ok();
        assert_eq!(answered.json::<Value>()["status"], "done");
        assert!(!answered.text().contains("deliveryToken"));
    }

    #[tokio::test]
    async fn a_second_process_is_refused_while_the_first_holds_the_lease() {
        let (_s, server, bearer) = served().await;
        server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r1"}))
            .await
            .assert_status_ok();
        server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r2"}))
            .await
            .assert_status(axum::http::StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_long_ask_returns_as_soon_as_work_arrives() {
        let (s, server, bearer) = served().await;
        let db = s.db.clone();
        let branch = s.branch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            pull::enqueue(&db, &branch, "c1", start("late")).await.unwrap();
        });
        let started = std::time::Instant::now();
        let got = server
            .post("/hall-dispatch/v3/receive")
            .authorization_bearer(&bearer)
            .json(&json!({"receiverId": "r1", "waitSeconds": 20}))
            .await
            .json::<Value>();
        assert!(got["item"]["itemId"].is_string());
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
