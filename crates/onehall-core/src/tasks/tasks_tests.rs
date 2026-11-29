// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks_tests.rs
//! Authenticated in-process API and disposable databases only. No real engines.
use crate::members::tests::members_snapshot_tests::{capture, params, save};
use crate::members::tests::members_tests::{draft, member_dir, register, server, TEST_AUTH};
use onehall_store::testing::{fresh_disk_db, fresh_in_memory_db};
use axum_test::{TestResponse, TestServer};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde_json::{json, Value};

pub(crate) fn value(r: TestResponse) -> Value {
    assert_eq!(r.status_code(), 200, "{}", r.text());
    r.json()
}
pub(crate) async fn post(server: &TestServer, command: &str, input: Value) -> TestResponse {
    server
        .post(&format!("/api/{command}"))
        .add_header("authorization", TEST_AUTH)
        .json(&input)
        .await
}
pub(crate) async fn fixture(
    server: &TestServer,
    root: &std::path::Path,
    name: &str,
) -> (Value, Value) {
    let path = member_dir(root, name);
    let member = value(register(server, draft(&path)).await);
    let candidate = capture(server, &member).await;
    let saved = value(save(server, &params(&member, &candidate)).await);
    (member, saved)
}
pub(crate) fn input(member: &Value, snapshot: &Value) -> Value {
    json!({"draft":{"submissionId":uuid::Uuid::new_v4().to_string(),"memberId":member["memberId"],
        "snapshotId":snapshot["snapshotId"],"projectId":null,"purpose":"work","title":"Review fixture","description":"private task fixture body"}})
}
async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    assert!(["hall_task", "hall_task_attempt", "hall_task_history"].contains(&table));
    db.query_one(Statement::from_string(
        DbBackend::Sqlite,
        format!("SELECT COUNT(*) AS n FROM {table}"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "n")
    .unwrap()
}


#[tokio::test]
async fn draft_creation_is_concurrently_idempotent_and_never_creates_an_execution() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_disk_db(dir.path()).await;
    let conn = db.conn.clone();
    let server = server(db, dir.path());
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let input = input(&m, &s);
    let (a, b) = tokio::join!(
        post(&server, "hall_create_task", input.clone()),
        post(&server, "hall_create_task", input.clone())
    );
    let a = value(a);
    assert_eq!(a, value(b));
    assert_eq!(a["status"], "draft");
    assert_eq!(a["launchAllowed"], false);
    assert_eq!(a["runtimeVerified"], false);
    assert!(a.get("description").is_none());
    assert!(!a.to_string().contains("payload"));
    assert_eq!(count(&conn, "hall_task").await, 1);
    assert_eq!(count(&conn, "hall_task_history").await, 1);
    assert_eq!(count(&conn, "hall_task_attempt").await, 0);
    let mut changed = input;
    changed["draft"]["title"] = json!("different");
    assert_eq!(
        post(&server, "hall_create_task", changed)
            .await
            .status_code(),
        409
    );
    assert_eq!(
        crate::members::tests::members_tests::list(&server).await[0]["enabled"],
        false
    );
}

#[tokio::test]
async fn edits_are_cas_drafts_only_and_replayed_creation_keeps_the_original_identity() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(fresh_in_memory_db().await, dir.path());
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let input = input(&m, &s);
    let a = value(post(&server, "hall_create_task", input.clone()).await);
    let id = a["taskId"].clone();
    let edit = json!({"taskId":id,"expectedRevision":1,"draft":{"title":"Changed","description":"new explicit task text"}});
    let (x, y) = tokio::join!(
        post(&server, "hall_edit_task", edit.clone()),
        post(&server, "hall_edit_task", edit)
    );
    let statuses = [x.status_code().as_u16(), y.status_code().as_u16()];
    assert!(statuses.contains(&200) && statuses.contains(&409));
    assert_eq!(
        post(
            &server,
            "hall_cancel_task",
            json!({"taskId":id,"expectedRevision":1})
        )
        .await
        .status_code(),
        409
    );
    value(
        post(
            &server,
            "hall_cancel_task",
            json!({"taskId":id,"expectedRevision":2}),
        )
        .await,
    );
    assert_eq!(
        post(
            &server,
            "hall_edit_task",
            json!({"taskId":id,"expectedRevision":3,"draft":{"title":"No","description":""}})
        )
        .await
        .status_code(),
        409
    );
    let repeated = value(post(&server, "hall_create_task", input).await);
    assert_eq!(repeated["taskId"], id);
    assert_eq!(repeated["status"], "cancelled");
    let detail = value(post(&server, "hall_get_task", json!({"taskId":id})).await);
    assert_eq!(detail["revision"], 3);
    assert_eq!(detail["history"].as_array().unwrap().len(), 3);
    assert_eq!(detail["attempts"], json!([]));
    assert_eq!(detail["history"][0]["action"], "draft_cancelled");
    assert_eq!(detail["description"], "new explicit task text");
}

#[tokio::test]
async fn member_project_and_snapshot_bindings_cannot_be_forged_or_crossed() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(fresh_in_memory_db().await, dir.path());
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let (other, _) = fixture(&server, dir.path(), "other").await;
    let mut cross = input(&m, &s);
    cross["draft"]["memberId"] = other["memberId"].clone();
    assert_eq!(
        post(&server, "hall_create_task", cross).await.status_code(),
        400
    );
    let mut wrong = input(&m, &s);
    wrong["draft"]["projectId"] = json!(99);
    assert_eq!(
        post(&server, "hall_create_task", wrong).await.status_code(),
        400
    );
    for field in ["status", "enabled", "launchAllowed", "attemptId"] {
        let mut forged = input(&m, &s);
        forged["draft"][field] = json!("running");
        assert!(post(&server, "hall_create_task", forged)
            .await
            .status_code()
            .is_client_error());
    }
    let mut omitted = input(&m, &s);
    omitted["draft"]
        .as_object_mut()
        .unwrap()
        .remove("projectId");
    assert!(post(&server, "hall_create_task", omitted)
        .await
        .status_code()
        .is_client_error());
}

#[tokio::test]
async fn history_keeps_saved_snapshot_after_member_and_configuration_change() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(fresh_in_memory_db().await, dir.path());
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let created = value(post(&server, "hall_create_task", input(&m, &s)).await);
    value(post(&server,"hall_update_member",json!({"memberId":m["memberId"],"expectedRevision":1,"draft":{"name":"Renamed","role":"Other","assistantUid":null}})).await);
    std::fs::write(
        dir.path().join("member/agent.yaml"),
        "invalid current declaration: [",
    )
    .unwrap();
    let d = value(
        post(
            &server,
            "hall_get_task",
            json!({"taskId":created["taskId"]}),
        )
        .await,
    );
    assert_eq!(d["snapshot"]["snapshotId"], s["snapshotId"]);
    assert_eq!(d["snapshot"]["memberRevision"], 1);
    assert_eq!(
        d["snapshot"]["snapshotVersion"],
        s["summary"]["snapshotVersion"]
    );
    let rows = value(
        post(
            &server,
            "hall_list_tasks",
            json!({"filter":{"memberId":m["memberId"],"unassignedProject":true}}),
        )
        .await,
    );
    assert_eq!(rows, json!([created]));
    assert!(!rows.to_string().contains("private task fixture body"));
}

#[tokio::test]
async fn all_task_routes_require_authentication_and_bad_records_hide_storage_details() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_in_memory_db().await;
    let conn = db.conn.clone();
    let server = server(db, dir.path());
    for command in [
        "hall_create_task",
        "hall_list_tasks",
        "hall_get_task",
        "hall_edit_task",
        "hall_cancel_task",
    ] {
        assert_eq!(
            server
                .post(&format!("/api/{command}"))
                .json(&json!({}))
                .await
                .status_code(),
            401
        );
    }
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let created = value(post(&server, "hall_create_task", input(&m, &s)).await);
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE hall_execution_snapshot SET payload='private invalid \
        fixture'",
    ))
    .await
    .unwrap();
    let r = post(
        &server,
        "hall_get_task",
        json!({"taskId":created["taskId"]}),
    )
    .await;
    assert_eq!(r.status_code(), 500);
    assert!(!r.text().contains("private invalid fixture"));
    assert!(!r.text().contains("SELECT"));
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE hall_task SET request_hash='corrupt'",
    ))
    .await
    .unwrap();
    assert_eq!(
        post(&server, "hall_list_tasks", json!({}))
            .await
            .status_code(),
        500
    );
}


#[tokio::test]
async fn explicit_project_filters_and_replays_preserve_historical_project_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_in_memory_db().await;
    let conn = db.conn.clone();
    let project = onehall_store::service::folder_service::add_folder(&conn, "/fixture/project")
        .await
        .unwrap();
    let server = server(db, dir.path());
    let path = member_dir(dir.path(), "project-member");
    let mut m_draft = draft(&path);
    m_draft["projectId"] = json!(project.id);
    let m = value(register(&server, m_draft).await);
    let c = capture(&server, &m).await;
    let saved = value(save(&server, &params(&m, &c)).await);
    assert_eq!(saved["projectId"], project.id);
    let mut request = input(&m, &saved);
    request["draft"]["projectId"] = json!(project.id);
    let t = value(post(&server, "hall_create_task", request.clone()).await);
    assert_eq!(
        value(
            post(
                &server,
                "hall_list_tasks",
                json!({"filter":{"projectId":project.id}})
            )
            .await
        ),
        json!([t.clone()])
    );
    assert_eq!(
        value(
            post(
                &server,
                "hall_list_tasks",
                json!({"filter":{"unassignedProject":true}})
            )
            .await
        ),
        json!([])
    );
    assert_eq!(
        post(
            &server,
            "hall_list_tasks",
            json!({"filter":{"unassignedProject":true,"projectId":project.id}})
        )
        .await
        .status_code(),
        400
    );
    conn.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "UPDATE folder SET deleted_at=? WHERE id=?",
        vec![chrono::Utc::now().into(), project.id.into()],
    ))
    .await
    .unwrap();
    assert_eq!(
        value(post(&server, "hall_create_task", request.clone()).await),
        t
    );
    request["draft"]["submissionId"] = json!(uuid::Uuid::new_v4().to_string());
    assert_eq!(
        post(&server, "hall_create_task", request)
            .await
            .status_code(),
        400
    );
    let detail = value(post(&server, "hall_get_task", json!({"taskId":t["taskId"]})).await);
    assert_eq!(detail["projectId"], project.id);
}

#[tokio::test]
async fn draft_history_corruption_cannot_be_presented_as_valid_execution_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_in_memory_db().await;
    let conn = db.conn.clone();
    let server = server(db, dir.path());
    let (m, s) = fixture(&server, dir.path(), "member").await;
    let t = value(post(&server, "hall_create_task", input(&m, &s)).await);
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE hall_task SET status='running'",
    ))
    .await
    .unwrap();
    assert_eq!(
        post(&server, "hall_list_tasks", json!({}))
            .await
            .status_code(),
        500
    );
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE hall_task SET status='draft'",
    ))
    .await
    .unwrap();
    conn.execute(Statement::from_string(
        DbBackend::Sqlite,
        "DELETE FROM hall_task_history",
    ))
    .await
    .unwrap();
    assert_eq!(
        post(&server, "hall_get_task", json!({"taskId":t["taskId"]}))
            .await
            .status_code(),
        500
    );
}
