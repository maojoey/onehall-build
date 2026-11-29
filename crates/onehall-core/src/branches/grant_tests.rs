// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/grant_tests.rs
use super::{grant, inbox, trust};
use crate::{
    error::HallError,
    db::test_helpers::fresh_disk_db,
    {members::tests::members_tests::server, tasks::tasks_tests::fixture},
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::sync::Mutex;

#[derive(Default)]
struct FakeStarter {
    calls: Mutex<Vec<(String, i64)>>,
    fail: Mutex<bool>,
}
#[async_trait::async_trait]
impl grant::Starter for FakeStarter {
    async fn start(&self, task: String, revision: i64) -> Result<(), HallError> {
        if *self.fail.lock().unwrap() {
            return Err(HallError::permission_denied("busy"));
        }
        self.calls.lock().unwrap().push((task, revision));
        Ok(())
    }
}

struct Setup {
    db: DatabaseConnection,
    issuer: trust::VerifiedIssuer,
    issuer_id: String,
    member_id: String,
    _dir: tempfile::TempDir,
    _api: axum_test::TestServer,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_disk_db(dir.path()).await;
    let conn = db.conn.clone();
    let api = server(db, dir.path());
    let (member, _) = fixture(&api, dir.path(), "grant-member").await;
    let member_id = member["memberId"].as_str().unwrap().to_owned();
    crate::members::hall_set_member_enabled_core(&conn, member_id.clone(), true)
        .await
        .unwrap();
    let a = trust::create_local(&conn, "HQ").await.unwrap();
    let issuer = trust::authenticate(&conn, &a.issuer_id, &a.secret)
        .await
        .unwrap();
    Setup {
        db: conn,
        issuer,
        issuer_id: a.issuer_id,
        member_id,
        _dir: dir,
        _api: api,
    }
}

fn rule(s: &Setup, revision: i64, auto_start: bool, names: &[(&str, &str)]) -> grant::Save {
    grant::Save {
        issuer_id: s.issuer_id.clone(),
        expected_revision: revision,
        tier: grant::Tier::Workspace,
        auto_start,
        rules: "Stay in the workspace.".into(),
        max_running: 2,
        enabled: true,
        read_owner_sessions: None,
        workspaces: names
            .iter()
            .map(|(m, n)| grant::Workspace {
                member_id: (*m).into(),
                name: (*n).into(),
            })
            .collect(),
    }
}

async fn send(s: &Setup, member_ref: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    inbox::receive_verified(
        &s.db,
        &s.issuer,
        inbox::Envelope {
            dispatch_id: id.clone(),
            member_ref: member_ref.into(),
            title: "Summarize".into(),
            description: "Summarize the notes".into(),
        },
    )
    .await
    .unwrap();
    id
}

async fn run_state(db: &DatabaseConnection, dispatch: &str) -> Option<(String, String)> {
    db.query_one(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT state,reason FROM hall_branch_grant_run WHERE dispatch_id=?",
        vec![dispatch.into()],
    ))
    .await
    .unwrap()
    .map(|r| {
        (
            r.try_get::<String>("", "state").unwrap(),
            r.try_get::<String>("", "reason").unwrap(),
        )
    })
}

async fn inbox_status(s: &Setup, dispatch: &str) -> String {
    inbox::get(&s.db, &s.issuer_id, dispatch)
        .await
        .unwrap()
        .receipt
        .status
}

#[tokio::test]
async fn a_matching_intake_is_accepted_approved_and_started_exactly_once() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    // The 0.39 panel sends "worker" for "let the branch choose".
    let id = send(&s, "worker").await;
    let starter = FakeStarter::default();
    grant::tick(&s.db, &starter).await.unwrap();
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "accepted");
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "started");
    let calls = starter.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let task = crate::tasks::get_task(&s.db, calls[0].0.clone())
        .await
        .unwrap();
    assert_eq!(task.task.status, "queued");
    assert_eq!(task.task.revision, calls[0].1);
    // The approved plan records the rule's tier and runs in the tier's mode.
    let plan = crate::tasks::review::approved_plan(&s.db, &calls[0].0)
        .await
        .unwrap();
    assert_eq!(plan.intake_tier.as_deref(), Some("workspace"));
    assert_eq!(plan.mode, "workspace-write");
    // The owner's rules reach the agent ahead of the task.
    let rules = grant::rules_for_task(&s.db, &calls[0].0).await.unwrap();
    assert_eq!(rules.as_deref(), Some("Stay in the workspace."));
    assert_eq!(
        grant::with_rules(rules.as_deref(), "Do it".into()),
        "Rules from this computer's owner:\nStay in the workspace.\n\nDo it"
    );
    assert_eq!(grant::with_rules(None, "Do it".into()), "Do it");
}

#[tokio::test]
async fn a_named_workspace_is_matched_by_name_or_member_id() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let by_name = send(&s, "notes").await;
    let by_id = send(&s, &s.member_id.clone()).await;
    grant::tick(&s.db, &FakeStarter::default()).await.unwrap();
    assert_eq!(inbox_status(&s, &by_name).await, "accepted");
    assert_eq!(inbox_status(&s, &by_id).await, "accepted");
}

#[tokio::test]
async fn an_unknown_workspace_is_refused_with_a_reason() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "payroll").await;
    let starter = FakeStarter::default();
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "rejected");
    let (state, reason) = run_state(&s.db, &id).await.unwrap();
    assert_eq!(state, "rejected");
    assert!(reason.contains("not in the intake rule"));
    assert!(starter.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_auto_start_the_intake_waits_for_a_person() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, false, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    grant::tick(&s.db, &FakeStarter::default()).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "awaiting_confirmation");
    assert!(run_state(&s.db, &id).await.is_none());
}

#[tokio::test]
async fn an_unnamed_request_with_several_workspaces_is_left_for_a_person() {
    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let (other, _) = fixture(&s._api, dir.path(), "second-member").await;
    let other = other["memberId"].as_str().unwrap().to_owned();
    grant::save(
        &s.db,
        rule(&s, 0, true, &[(&s.member_id, "notes"), (&other, "drafts")]),
    )
    .await
    .unwrap();
    let id = send(&s, "worker").await;
    grant::tick(&s.db, &FakeStarter::default()).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "awaiting_confirmation");
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "manual");
}

#[tokio::test]
async fn a_switched_off_member_is_refused() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    crate::members::hall_set_member_enabled_core(&s.db, s.member_id.clone(), false)
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    grant::tick(&s.db, &FakeStarter::default()).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "rejected");
    assert!(run_state(&s.db, &id)
        .await
        .unwrap()
        .1
        .contains("switched off"));
}

#[tokio::test]
async fn a_failed_start_stays_approved_and_is_retried() {
    let s = setup().await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    let starter = FakeStarter::default();
    *starter.fail.lock().unwrap() = true;
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "approved");
    *starter.fail.lock().unwrap() = false;
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "started");
    assert_eq!(starter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn switching_the_rule_off_hands_accepted_work_back_to_a_person() {
    let s = setup().await;
    let saved = grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    let starter = FakeStarter::default();
    *starter.fail.lock().unwrap() = true;
    grant::tick(&s.db, &starter).await.unwrap();
    let mut off = rule(&s, saved.revision, true, &[(&s.member_id, "notes")]);
    off.enabled = false;
    grant::save(&s.db, off).await.unwrap();
    *starter.fail.lock().unwrap() = false;
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "manual");
    assert!(starter.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn saving_checks_revision_names_and_trust() {
    let s = setup().await;
    let first = grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    assert_eq!(first.tier, grant::Tier::Workspace);
    // A second "create" and a stale edit are both conflicts.
    assert!(grant::save(&s.db, rule(&s, 0, true, &[])).await.is_err());
    assert!(grant::save(&s.db, rule(&s, first.revision + 1, true, &[]))
        .await
        .is_err());
    assert!(
        grant::save(&s.db, rule(&s, first.revision, true, &[(&s.member_id, "bad name")]))
            .await
            .is_err()
    );
    let unknown = uuid::Uuid::new_v4().to_string();
    assert!(
        grant::save(&s.db, rule(&s, first.revision, true, &[(&unknown, "x")]))
            .await
            .is_err()
    );
    trust::revoke_local(&s.db, &s.issuer_id, 1).await.unwrap();
    assert!(
        grant::save(&s.db, rule(&s, first.revision, true, &[(&s.member_id, "notes")]))
            .await
            .is_err()
    );
}

async fn drop_snapshots(s: &Setup) {
    s.db.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "DELETE FROM hall_execution_snapshot WHERE member_id=?",
        vec![s.member_id.clone().into()],
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn a_workspace_without_a_snapshot_is_frozen_and_started() {
    let s = setup().await;
    drop_snapshots(&s).await;
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    let starter = FakeStarter::default();
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "accepted");
    assert_eq!(run_state(&s.db, &id).await.unwrap().0, "started");
    let frozen = crate::members::hall_list_member_snapshots_core(&s.db, s.member_id.clone())
        .await
        .unwrap();
    assert_eq!(frozen.len(), 1);
}

#[tokio::test]
async fn a_workspace_whose_directory_is_gone_is_refused_instead_of_frozen() {
    let s = setup().await;
    drop_snapshots(&s).await;
    std::fs::remove_dir_all(s._dir.path().join("grant-member")).unwrap();
    grant::save(&s.db, rule(&s, 0, true, &[(&s.member_id, "notes")]))
        .await
        .unwrap();
    let id = send(&s, "notes").await;
    let starter = FakeStarter::default();
    grant::tick(&s.db, &starter).await.unwrap();
    assert_eq!(inbox_status(&s, &id).await, "rejected");
    assert!(run_state(&s.db, &id)
        .await
        .unwrap()
        .1
        .contains("configuration"));
    assert!(starter.calls.lock().unwrap().is_empty());
}
