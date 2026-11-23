use super::{
    grant, inbox, pull,
    puller::{self, Creds, Hq, SessionHost, Taken},
    trust,
};
use crate::{
    app_error::AppCommandError,
    db::test_helpers::{fresh_disk_db, fresh_in_memory_db},
    hall::{members_tests::server, tasks_tests::fixture},
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde_json::{json, Value};
use std::sync::Mutex;

fn sql(q: &str, v: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, q, v)
}

/// Headquarters reached in-process; the real wire shape still goes through serde.
struct LocalHq {
    db: DatabaseConnection,
    branch: pull::VerifiedBranch,
    drop_replies: Mutex<bool>,
}
#[async_trait::async_trait]
impl Hq for LocalHq {
    async fn receive(&self, from: &Creds, _wait: u64) -> Result<Option<Taken>, AppCommandError> {
        let claim = pull::claim(&self.db, &self.branch, &from.receiver_id).await?;
        Ok(claim.map(|c| {
            serde_json::from_value(serde_json::to_value(c).unwrap()).expect("wire shape")
        }))
    }
    async fn reply(
        &self,
        _from: &Creds,
        item_id: &str,
        token: &str,
        result: &Value,
        is_error: bool,
    ) -> Result<(), AppCommandError> {
        if *self.drop_replies.lock().unwrap() {
            return Err(AppCommandError::network("lost"));
        }
        pull::reply(&self.db, &self.branch, item_id, token, result, is_error)
            .await
            .map(|_| ())
    }
}

#[derive(Default)]
struct FakeHost {
    cancelled: Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl SessionHost for FakeHost {
    async fn cancel(&self, task_id: &str) -> Result<bool, AppCommandError> {
        self.cancelled.lock().unwrap().push(task_id.into());
        Ok(true)
    }
}

struct World {
    branch_db: DatabaseConnection,
    hq_db: DatabaseConnection,
    hq: LocalHq,
    hq_branch_id: String,
    issuer_id: String,
    member_id: String,
    from: Creds,
    host: FakeHost,
    _dir: tempfile::TempDir,
    _api: axum_test::TestServer,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let branch_db = fresh_disk_db(dir.path()).await;
    let conn = branch_db.conn.clone();
    let api = server(branch_db, dir.path());
    let (member, _) = fixture(&api, dir.path(), "pull-member").await;
    let member_id = member["memberId"].as_str().unwrap().to_owned();
    crate::hall::members::hall_set_member_enabled_core(&conn, member_id.clone(), true)
        .await
        .unwrap();
    let sender = trust::create_local(&conn, "HQ").await.unwrap();

    let hq_db = fresh_in_memory_db().await.conn.clone();
    let hq_branch_id = uuid::Uuid::new_v4().to_string();
    let connection = crate::db::service::remote_workspace_connection_service::create(
        &hq_db,
        "Branch",
        "http://127.0.0.1:1",
        "token",
        &[],
    )
    .await
    .unwrap();
    hq_db
        .execute(sql(
            "INSERT INTO hall_branch(id,name,connection_id) \
             VALUES(?,'Branch',?)",
            vec![hq_branch_id.clone().into(), connection.id.into()],
        ))
        .await
        .unwrap();
    let credential = pull::create_credential(&hq_db, &hq_branch_id).await.unwrap();
    let verified = pull::authenticate(&hq_db, &hq_branch_id, &credential.secret)
        .await
        .unwrap();
    puller::save_source(
        &conn,
        puller::SaveSource {
            issuer_id: sender.issuer_id.clone(),
            base_url: "http://127.0.0.1:1".into(),
            branch_id: hq_branch_id.clone(),
            secret: credential.secret.clone(),
        },
    )
    .await
    .unwrap();
    let from = puller_sources(&conn).await.remove(0);
    World {
        branch_db: conn,
        hq: LocalHq {
            db: hq_db.clone(),
            branch: verified,
            drop_replies: Mutex::new(false),
        },
        hq_db,
        hq_branch_id,
        issuer_id: sender.issuer_id,
        member_id,
        from,
        host: FakeHost::default(),
        _dir: dir,
        _api: api,
    }
}

async fn puller_sources(db: &DatabaseConnection) -> Vec<Creds> {
    use sea_orm::FromQueryResult;
    Creds::find_by_statement(sql(
        "SELECT issuer_id,base_url,branch_id,secret,receiver_id FROM hall_pull_source",
        vec![],
    ))
    .all(db)
    .await
    .unwrap()
}

fn start(workspace: &str, text: &str) -> pull::Operation {
    pull::Operation::StartSession(pull::StartSession {
        workspace: workspace.into(),
        text: text.into(),
        title: None,
        fork_from: None,
    })
}

async fn visit(w: &World) -> Result<usize, AppCommandError> {
    puller::visit(&w.branch_db, &w.hq, &w.host, &w.from, 0).await
}

async fn count(db: &DatabaseConnection, table: &str, filter: &str) -> i64 {
    assert!(table.starts_with("hall_"));
    db.query_one(Statement::from_string(
        DbBackend::Sqlite,
        format!("SELECT COUNT(*) AS n FROM {table} WHERE {filter}"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "n")
    .unwrap()
}

#[tokio::test]
async fn pulled_work_is_filed_from_the_trusted_sender_and_answered() {
    let w = world().await;
    let item = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("worker", "Summarize the notes"))
        .await
        .unwrap();
    assert_eq!(visit(&w).await.unwrap(), 1);
    let done = pull::item(&w.hq_db, &w.hq_branch_id, &item.item_id).await.unwrap();
    assert_eq!(done.status, "done");
    let result = done.result().unwrap();
    let session = result["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(result["status"], "awaiting_confirmation");
    let filed = inbox::get(&w.branch_db, &w.issuer_id, &session).await.unwrap();
    assert_eq!(filed.receipt.title, "Summarize the notes");
    // Nothing is left to do on the next visit.
    assert_eq!(visit(&w).await.unwrap(), 0);
}

#[tokio::test]
async fn pulled_work_still_goes_through_the_intake_rule() {
    let w = world().await;
    grant::save(
        &w.branch_db,
        grant::Save {
            issuer_id: w.issuer_id.clone(),
            expected_revision: 0,
            tier: grant::Tier::ReadOnly,
            auto_start: true,
            rules: String::new(),
            max_running: 1,
            enabled: true,
            read_owner_sessions: None,
            workspaces: vec![grant::Workspace {
                member_id: w.member_id.clone(),
                name: "notes".into(),
            }],
        },
    )
    .await
    .unwrap();
    let ok = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("notes", "Read it"))
        .await
        .unwrap();
    let bad = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c2", start("payroll", "Read it"))
        .await
        .unwrap();
    assert_eq!(visit(&w).await.unwrap(), 2);
    // The sender learns the rule will start it, rather than that it waits.
    let status = |id: String| {
        let db = w.hq_db.clone();
        let branch = w.hq_branch_id.clone();
        async move {
            pull::item(&db, &branch, &id).await.unwrap().result().unwrap()["status"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    assert_eq!(status(ok.item_id.clone()).await, "starting");
    assert_eq!(status(bad.item_id.clone()).await, "awaiting_confirmation");
    struct Never;
    #[async_trait::async_trait]
    impl grant::Starter for Never {
        async fn start(&self, _t: String, _r: i64) -> Result<(), AppCommandError> {
            Ok(())
        }
    }
    grant::tick(&w.branch_db, &Never).await.unwrap();
    let ok_session = pull::item(&w.hq_db, &w.hq_branch_id, &ok.item_id)
        .await
        .unwrap()
        .result()
        .unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let bad_session = pull::item(&w.hq_db, &w.hq_branch_id, &bad.item_id)
        .await
        .unwrap()
        .result()
        .unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        inbox::get(&w.branch_db, &w.issuer_id, &ok_session).await.unwrap().receipt.status,
        "accepted"
    );
    assert_eq!(
        inbox::get(&w.branch_db, &w.issuer_id, &bad_session).await.unwrap().receipt.status,
        "rejected"
    );
    // The sender can read why, through the same queue.
    let read = pull::enqueue(
        &w.hq_db,
        &w.hq_branch_id,
        "r1",
        pull::Operation::ReadSession(pull::ReadSession {
            session_id: bad_session,
            limit: None,
            cursor: None,
        }),
    )
    .await
    .unwrap();
    visit(&w).await.unwrap();
    let answer = pull::item(&w.hq_db, &w.hq_branch_id, &read.item_id)
        .await
        .unwrap()
        .result()
        .unwrap();
    assert_eq!(answer["intake"]["state"], "rejected");
    assert!(answer["intake"]["reason"]
        .as_str()
        .unwrap()
        .contains("not in the intake rule"));
}

#[tokio::test]
async fn a_lost_reply_is_resent_and_the_work_is_not_filed_twice() {
    let w = world().await;
    let item = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("worker", "Once only"))
        .await
        .unwrap();
    *w.hq.drop_replies.lock().unwrap() = true;
    assert!(visit(&w).await.is_err());
    assert_eq!(
        pull::item(&w.hq_db, &w.hq_branch_id, &item.item_id).await.unwrap().status,
        "claimed"
    );
    assert_eq!(count(&w.branch_db, "hall_branch_inbox", "1=1").await, 1);
    *w.hq.drop_replies.lock().unwrap() = false;
    visit(&w).await.unwrap();
    assert_eq!(
        pull::item(&w.hq_db, &w.hq_branch_id, &item.item_id).await.unwrap().status,
        "done"
    );
    assert_eq!(count(&w.branch_db, "hall_branch_inbox", "1=1").await, 1);
    assert_eq!(count(&w.branch_db, "hall_pull_taken", "replied=1").await, 1);
}

#[tokio::test]
async fn a_restart_between_taking_and_finishing_repeats_safe_work_only() {
    let w = world().await;
    let a = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("worker", "Safe to repeat"))
        .await
        .unwrap();
    let b = pull::enqueue(
        &w.hq_db,
        &w.hq_branch_id,
        "c2",
        pull::Operation::SendMessage(pull::SendMessage {
            session_id: "t1".into(),
            text: "next".into(),
        }),
    )
    .await
    .unwrap();
    // Take both, then "crash" before anything is done: no outcome, not replied.
    for item in [&a, &b] {
        let claim = pull::claim(&w.hq_db, &w.hq.branch, &w.from.receiver_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.item_id, item.item_id);
        let taken: Taken =
            serde_json::from_value(serde_json::to_value(&claim).unwrap()).unwrap();
        w.branch_db
            .execute(sql(
                "INSERT INTO hall_pull_taken \
                 (issuer_id,item_id,delivery_token,operation,client_id,args,created_at,updated_at) \
                 VALUES(?,?,?,?,?,?,'x','x')",
                vec![
                    w.issuer_id.clone().into(),
                    taken.item_id.into(),
                    taken.delivery_token.into(),
                    taken.operation.name().into(),
                    taken.client_id.into(),
                    serde_json::to_string(&taken.operation).unwrap().into(),
                ],
            ))
            .await
            .unwrap();
    }
    visit(&w).await.unwrap();
    let first = pull::item(&w.hq_db, &w.hq_branch_id, &a.item_id).await.unwrap();
    assert_eq!(first.status, "done");
    assert_eq!(count(&w.branch_db, "hall_branch_inbox", "1=1").await, 1);
    // A follow-up message is never run a second time.
    let second = pull::item(&w.hq_db, &w.hq_branch_id, &b.item_id).await.unwrap();
    assert_eq!(second.status, "failed");
    assert!(second.result().unwrap()["message"]
        .as_str()
        .unwrap()
        .contains("restarted"));
}

#[tokio::test]
async fn a_revoked_sender_gets_errors_and_nothing_is_filed() {
    let w = world().await;
    trust::revoke_local(&w.branch_db, &w.issuer_id, 1).await.unwrap();
    // A revoked sender's source is not even visited.
    pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("worker", "Nope"))
        .await
        .unwrap();
    let result = puller::execute(
        &w.branch_db,
        &w.host,
        &w.issuer_id,
        "c1",
        &start("worker", "Nope"),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(count(&w.branch_db, "hall_branch_inbox", "1=1").await, 0);
}

#[tokio::test]
async fn stopping_unstarted_work_withdraws_it() {
    let w = world().await;
    let item = pull::enqueue(&w.hq_db, &w.hq_branch_id, "c1", start("worker", "Hold on"))
        .await
        .unwrap();
    visit(&w).await.unwrap();
    let session = pull::item(&w.hq_db, &w.hq_branch_id, &item.item_id)
        .await
        .unwrap()
        .result()
        .unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let stop = pull::enqueue(
        &w.hq_db,
        &w.hq_branch_id,
        "s1",
        pull::Operation::StopSession(pull::StopSession {
            session_id: session.clone(),
        }),
    )
    .await
    .unwrap();
    visit(&w).await.unwrap();
    let answer = pull::item(&w.hq_db, &w.hq_branch_id, &stop.item_id)
        .await
        .unwrap()
        .result()
        .unwrap();
    assert_eq!(answer["stopRequested"], true);
    assert_eq!(
        inbox::get(&w.branch_db, &w.issuer_id, &session).await.unwrap().receipt.status,
        "rejected"
    );
    assert!(w.host.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_source_needs_a_trusted_sender_and_never_lists_its_secret() {
    let w = world().await;
    let listed = serde_json::to_string(&puller::list_sources(&w.branch_db).await.unwrap()).unwrap();
    assert!(!listed.contains(&w.from.secret));
    let stranger = uuid::Uuid::new_v4().to_string();
    assert!(puller::save_source(
        &w.branch_db,
        puller::SaveSource {
            issuer_id: stranger,
            base_url: "http://127.0.0.1:1".into(),
            branch_id: w.hq_branch_id.clone(),
            secret: w.from.secret.clone(),
        },
    )
    .await
    .is_err());
}

struct Idle;
#[async_trait::async_trait]
impl grant::Starter for Idle {
    async fn start(&self, _t: String, _r: i64) -> Result<(), AppCommandError> {
        Ok(())
    }
}

async fn auto_rule(w: &World) {
    grant::save(
        &w.branch_db,
        grant::Save {
            issuer_id: w.issuer_id.clone(),
            expected_revision: 0,
            tier: grant::Tier::Workspace,
            auto_start: true,
            rules: String::new(),
            max_running: 1,
            enabled: true,
            read_owner_sessions: None,
            workspaces: vec![grant::Workspace {
                member_id: w.member_id.clone(),
                name: "notes".into(),
            }],
        },
    )
    .await
    .unwrap();
}

async fn ask(w: &World, client: &str, op: pull::Operation) -> Result<Value, Value> {
    let item = pull::enqueue(&w.hq_db, &w.hq_branch_id, client, op).await.unwrap();
    visit(w).await.unwrap();
    let done = pull::item(&w.hq_db, &w.hq_branch_id, &item.item_id).await.unwrap();
    let result = done.result().unwrap();
    if done.status == "done" {
        Ok(result)
    } else {
        Err(result)
    }
}

async fn task_of(w: &World, dispatch: &str) -> String {
    w.branch_db
        .query_one(sql(
            "SELECT task_id FROM hall_branch_task_binding WHERE issuer_id=? AND dispatch_id=?",
            vec![w.issuer_id.clone().into(), dispatch.into()],
        ))
        .await
        .unwrap()
        .expect("a task was made")
        .try_get("", "task_id")
        .unwrap()
}

/// Ends the task the way a finished run leaves it.
async fn finish(w: &World, task: &str, exited: bool) {
    let attempt: String = w
        .branch_db
        .query_one(sql(
            "SELECT attempt_id FROM hall_task_attempt WHERE task_id=? ORDER BY attempt_number DESC LIMIT 1",
            vec![task.into()],
        ))
        .await
        .unwrap()
        .expect("an attempt")
        .try_get("", "attempt_id")
        .unwrap();
    for (q, v) in [
        (
            "INSERT INTO hall_task_dispatch(attempt_id,claim_id,host_epoch,created_at) VALUES(?,?,'e','x')",
            vec![attempt.clone().into(), format!("claim-{attempt}").into()],
        ),
        (
            "INSERT INTO hall_task_runtime(attempt_id,claim_id,intent_id,intent_at,stage,runtime_kind,\
             conversation_id,external_session_id,exit_confirmed_at) VALUES(?,?,?,'x','terminal','cli',7,'ext-1',?)",
            vec![
                attempt.clone().into(),
                format!("claim-{attempt}").into(),
                format!("intent-{attempt}").into(),
                exited.then_some("x").into(),
            ],
        ),
        ("UPDATE hall_task SET status='succeeded' WHERE task_id=?", vec![task.into()]),
    ] {
        w.branch_db.execute(sql(q, v)).await.unwrap();
    }
}

fn message(session: &str, text: &str) -> pull::Operation {
    pull::Operation::SendMessage(pull::SendMessage {
        session_id: session.into(),
        text: text.into(),
    })
}

#[tokio::test]
async fn a_follow_up_goes_on_in_the_same_conversation_and_needs_the_first_to_end() {
    let w = world().await;
    auto_rule(&w).await;
    let started = ask(&w, "c1", start("notes", "First")).await.unwrap();
    let session = started["sessionId"].as_str().unwrap().to_owned();
    grant::tick(&w.branch_db, &Idle).await.unwrap();
    let first_task = task_of(&w, &session).await;

    // The first message has not ended: nothing is filed.
    let early = ask(&w, "m1", message(&session, "Second")).await.unwrap_err();
    assert!(early["message"].as_str().unwrap().contains("still working"));
    assert_eq!(count(&w.branch_db, "hall_pull_turn", "1=1").await, 0);

    // Over, but its process is not confirmed gone: still nothing.
    finish(&w, &first_task, false).await;
    let unsure = ask(&w, "m2", message(&session, "Second")).await.unwrap_err();
    assert!(unsure["message"].as_str().unwrap().contains("confirmed"));
    w.branch_db
        .execute(sql("UPDATE hall_task_runtime SET exit_confirmed_at='x'", vec![]))
        .await
        .unwrap();

    let sent = ask(&w, "m3", message(&session, "Second")).await.unwrap();
    assert_eq!(sent["sessionId"], session.as_str());
    let turn = sent["messageId"].as_str().unwrap().to_owned();
    assert_ne!(turn, session);
    let filed = inbox::get(&w.branch_db, &w.issuer_id, &turn).await.unwrap();
    assert_eq!(filed.receipt.title, "First");
    // It starts like any message, through the rule, and its plan names the
    // conversation it continues.
    grant::tick(&w.branch_db, &Idle).await.unwrap();
    let second_task = task_of(&w, &turn).await;
    assert_ne!(second_task, first_task);
    let plan = crate::hall::tasks::review::preview(&w.branch_db, &second_task)
        .await
        .unwrap();
    assert_eq!(
        plan.resume,
        Some(crate::hall::tasks::review::ResumeRef {
            conversation_id: 7,
            session_id: "ext-1".into()
        })
    );
    let first_plan = crate::hall::tasks::review::preview(&w.branch_db, &first_task)
        .await
        .unwrap();
    assert!(first_plan.resume.is_none());

    // The same message sent again changes nothing.
    let again = ask(&w, "m3", message(&session, "Second")).await.unwrap();
    assert_eq!(again["messageId"], turn.as_str());
    assert_eq!(count(&w.branch_db, "hall_pull_turn", "1=1").await, 1);
    // And a third waits for the second.
    let third = ask(&w, "m4", message(&session, "Third")).await.unwrap_err();
    assert!(third["message"].as_str().unwrap().contains("still working"));
}

#[tokio::test]
async fn reading_listing_and_stopping_follow_the_newest_message() {
    let w = world().await;
    auto_rule(&w).await;
    let session = ask(&w, "c1", start("notes", "First")).await.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    grant::tick(&w.branch_db, &Idle).await.unwrap();
    finish(&w, &task_of(&w, &session).await, true).await;
    let turn = ask(&w, "m1", message(&session, "Second")).await.unwrap()["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    // One session, however many messages.
    let listed = ask(
        &w,
        "l1",
        pull::Operation::ListSessions(pull::ListSessions {
            limit: None,
            cursor: None,
            include_owner: false,
        }),
    )
    .await
    .unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["sessionId"], session.as_str());
    assert_eq!(listed["sessions"][0]["turns"], 2);
    // The sender is told which workspace names it may ask for.
    assert_eq!(listed["workspaces"], serde_json::json!(["notes"]));
    let read = ask(
        &w,
        "r1",
        pull::Operation::ReadSession(pull::ReadSession {
            session_id: session.clone(),
            limit: None,
            cursor: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(read["sessionId"], session.as_str());
    assert_eq!(read["turn"], 1);
    // The unstarted second message is the one stop withdraws.
    let stopped = ask(
        &w,
        "s1",
        pull::Operation::StopSession(pull::StopSession {
            session_id: session.clone(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["stopRequested"], true);
    assert_eq!(
        inbox::get(&w.branch_db, &w.issuer_id, &turn).await.unwrap().receipt.status,
        "rejected"
    );
    // A message id is not a session id.
    let wrong = ask(&w, "m9", message(&turn, "Nope")).await.unwrap_err();
    assert!(wrong["message"].as_str().unwrap().contains("first message"));
}

async fn owner_rule(w: &World, revision: i64, enabled: bool, owner: Option<bool>) {
    grant::save(
        &w.branch_db,
        grant::Save {
            issuer_id: w.issuer_id.clone(),
            expected_revision: revision,
            tier: grant::Tier::ReadOnly,
            auto_start: false,
            rules: String::new(),
            max_running: 1,
            enabled,
            read_owner_sessions: owner,
            workspaces: vec![grant::Workspace {
                member_id: w.member_id.clone(),
                name: "notes".into(),
            }],
        },
    )
    .await
    .unwrap();
}

/// A Claude transcript the owner "had" in the member's folder, readable from
/// a relocated config directory so no real history is touched.
async fn owner_conversation(w: &World, folder_path: &str, transcript: &[Value], ext: &str) -> (i32, tempfile::TempDir) {
    use crate::{db::service::{conversation_service, folder_service}, models::AgentType};
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("projects").join("-owner");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join(format!("{ext}.jsonl")),
        transcript.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
    w.branch_db
        .execute(sql(
            "INSERT INTO agent_setting(agent_type,registry_id,enabled,sort_order,env_json,created_at,updated_at) \
             VALUES('\"claude_code\"','claude-code',1,0,?,'2026-11-19T00:00:00Z','2026-11-19T00:00:00Z') \
             ON CONFLICT(agent_type) DO UPDATE SET env_json=excluded.env_json",
            vec![json!({ "CLAUDE_CONFIG_DIR": home.path().to_string_lossy() }).to_string().into()],
        ))
        .await
        .unwrap();
    let folder = folder_service::ensure_folder_for_path(&w.branch_db, folder_path).await.unwrap();
    let c = conversation_service::create(&w.branch_db, folder.id, AgentType::ClaudeCode, Some("Plan the launch".into()), None)
        .await
        .unwrap();
    w.branch_db
        .execute(sql(
            "UPDATE conversation SET external_id=? WHERE id=?",
            vec![ext.into(), c.id.into()],
        ))
        .await
        .unwrap();
    (c.id, home)
}

fn record(kind: &str, uuid: &str, content: Value) -> Value {
    json!({"type": kind, "timestamp": "2026-11-19T10:00:00Z", "uuid": uuid,
        "sessionId": "owner-sess", "cwd": "/tmp/demo",
        "message": {"role": kind, "content": content}})
}

fn list_owner() -> pull::Operation {
    pull::Operation::ListSessions(pull::ListSessions { limit: None, cursor: None, include_owner: true })
}

fn read(id: &str) -> pull::Operation {
    pull::Operation::ReadSession(pull::ReadSession { session_id: id.into(), limit: None, cursor: None })
}

#[tokio::test]
async fn the_owners_sessions_open_only_when_the_rule_says_so_and_only_in_its_workspaces() {
    let w = world().await;
    let cwd: String = w
        .branch_db
        .query_one(sql("SELECT cwd FROM hall_member WHERE member_id=?", vec![w.member_id.clone().into()]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "cwd")
        .unwrap();
    let transcript = [record("user", "u1", json!([{"type":"text","text":"what is next"}]))];
    let (mine, _home) = owner_conversation(&w, &cwd, &transcript, "sess-a").await;
    let elsewhere = tempfile::tempdir().unwrap();
    let (other, _home2) = owner_conversation(&w, &elsewhere.path().to_string_lossy(), &transcript, "sess-b").await;
    let id = format!("owner:{mine}");

    // No rule at all.
    let listed = ask(&w, "o1", list_owner()).await.unwrap();
    assert_eq!(listed["sessions"], json!([]));
    assert!(ask(&w, "o2", read(&id)).await.is_err());

    // A rule that does not allow it.
    owner_rule(&w, 0, true, None).await;
    assert_eq!(ask(&w, "o3", list_owner()).await.unwrap()["sessions"], json!([]));
    assert!(ask(&w, "o4", read(&id)).await.is_err());

    // Allowed: its own workspace's session shows, the other folder's never.
    owner_rule(&w, 1, true, Some(true)).await;
    let listed = ask(&w, "o5", list_owner()).await.unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["sessionId"], id);
    assert!(ask(&w, "o6", read(&format!("owner:{other}"))).await.is_err());
    assert!(ask(&w, "o7", read("owner:999999")).await.is_err());
    assert!(ask(&w, "o8", read("owner:abc")).await.is_err());

    // Saving the rule without saying leaves the choice as it was.
    owner_rule(&w, 2, true, None).await;
    assert_eq!(ask(&w, "o9", list_owner()).await.unwrap()["sessions"].as_array().unwrap().len(), 1);

    // Turning the rule off closes it at once.
    owner_rule(&w, 3, false, None).await;
    assert_eq!(ask(&w, "o10", list_owner()).await.unwrap()["sessions"], json!([]));
    assert!(ask(&w, "o11", read(&id)).await.is_err());
}

#[tokio::test]
async fn an_owner_session_reads_as_words_only_and_nothing_can_change_it() {
    let w = world().await;
    let cwd: String = w
        .branch_db
        .query_one(sql("SELECT cwd FROM hall_member WHERE member_id=?", vec![w.member_id.clone().into()]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "cwd")
        .unwrap();
    let transcript = [
        record("user", "u1", json!([{"type":"text","text":"what is next"}])),
        record("assistant", "a1", json!([
            {"type":"text","text":"Ship the notes."},
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cat secret.txt"}}
        ])),
    ];
    let (conv, _home) = owner_conversation(&w, &cwd, &transcript, "sess-c").await;
    owner_rule(&w, 0, true, Some(true)).await;
    let id = format!("owner:{conv}");
    let before = count(&w.branch_db, "hall_branch_inbox", "1=1").await;
    let stamp = |db: &DatabaseConnection| {
        let db = db.clone();
        async move {
            db.query_one(sql("SELECT updated_at,external_id,title FROM conversation WHERE id=?", vec![conv.into()]))
                .await
                .unwrap()
                .map(|r| format!("{:?}", r))
        }
    };
    let snapshot = stamp(&w.branch_db).await;

    let got = ask(&w, "r1", read(&id)).await.unwrap();
    assert_eq!(got["readOnly"], true);
    assert_eq!(got["sessionId"], id);
    let turns = got["turns"].as_array().unwrap();
    let text: Vec<_> = turns.iter().map(|t| t["text"].as_str().unwrap().to_owned()).collect();
    assert!(text.iter().any(|t| t.contains("what is next")), "{text:?}");
    assert!(text.iter().any(|t| t.contains("Ship the notes.")), "{text:?}");
    assert!(!got.to_string().contains("secret.txt"), "tool input leaked: {got}");

    // Paging is by message.
    let page = ask(&w, "r2", pull::Operation::ReadSession(pull::ReadSession {
        session_id: id.clone(), limit: Some(1), cursor: None })).await.unwrap();
    assert_eq!(page["turns"].as_array().unwrap().len(), 1);
    assert_eq!(page["nextCursor"], "1");

    // Not a session the sender could write to or stop.
    let said = ask(&w, "r3", pull::Operation::SendMessage(pull::SendMessage {
        session_id: id.clone(), text: "hello".into() })).await.unwrap_err();
    assert!(said["message"].as_str().unwrap().contains("only be read"), "{said}");
    let stop = ask(&w, "r4", pull::Operation::StopSession(pull::StopSession { session_id: id })).await.unwrap_err();
    assert!(stop["message"].as_str().unwrap().contains("only be read"), "{stop}");

    // Nothing was written: no new work filed, the conversation as it was.
    assert_eq!(count(&w.branch_db, "hall_branch_inbox", "1=1").await, before);
    assert_eq!(stamp(&w.branch_db).await, snapshot);
}

async fn set_run(w: &World, task: &str, attempt_status: &str, task_status: &str) {
    for (q, s) in [
        ("UPDATE hall_task_attempt SET status=? WHERE task_id=?", attempt_status),
        ("UPDATE hall_task SET status=? WHERE task_id=?", task_status),
    ] {
        w.branch_db
            .execute(sql(q, vec![s.into(), task.into()]))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn work_waiting_for_a_person_says_so() {
    let w = world().await;
    let session = ask(&w, "c1", start("worker", "Hold on")).await.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let seen = ask(&w, "r1", read(&session)).await.unwrap();
    assert_eq!(seen["status"], "awaiting_confirmation");
    assert_eq!(seen["waitingFor"], "the branch owner to accept it");
}

#[tokio::test]
async fn queued_work_says_what_it_waits_for_and_stopped_work_reads_cancelled() {
    let w = world().await;
    auto_rule(&w).await;
    let first = ask(&w, "c1", start("notes", "First")).await.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    grant::tick(&w.branch_db, &Idle).await.unwrap();
    let first_task = task_of(&w, &first).await;
    set_run(&w, &first_task, "running", "running").await;
    let second = ask(&w, "c2", start("notes", "Second")).await.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    grant::tick(&w.branch_db, &Idle).await.unwrap();

    let seen = ask(&w, "r1", read(&second)).await.unwrap();
    assert_eq!(seen["status"], "queued");
    assert_eq!(seen["requestStatus"], "accepted");
    assert_eq!(seen["waitingFor"], "another run in this workspace to finish");

    // The earlier run stopped part way and waits for the owner to look at it.
    set_run(&w, &first_task, "interrupted", "interrupted").await;
    w.branch_db
        .execute(sql(
            "INSERT INTO hall_task_dispatch(attempt_id,claim_id,host_epoch,review_required,created_at) \
             SELECT attempt_id,'c','e',1,'x' FROM hall_task_attempt WHERE task_id=?",
            vec![first_task.clone().into()],
        ))
        .await
        .unwrap();
    let seen = ask(&w, "r2", read(&second)).await.unwrap();
    assert_eq!(
        seen["waitingFor"],
        "the branch owner to review an earlier run in this workspace"
    );

    // Stopping it ends its task too, and both views say so.
    let stopped = ask(
        &w,
        "s1",
        pull::Operation::StopSession(pull::StopSession {
            session_id: second.clone(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["stopRequested"], true);
    let seen = ask(&w, "r3", read(&second)).await.unwrap();
    assert_eq!(seen["status"], "cancelled");
    assert_eq!(seen["requestStatus"], "accepted");
    assert!(seen.get("waitingFor").is_none());
    let listed = ask(
        &w,
        "l1",
        pull::Operation::ListSessions(pull::ListSessions {
            limit: None,
            cursor: None,
            include_owner: false,
        }),
    )
    .await
    .unwrap();
    let mine = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["sessionId"] == second.as_str())
        .unwrap();
    assert_eq!(mine["status"], "cancelled");
}
