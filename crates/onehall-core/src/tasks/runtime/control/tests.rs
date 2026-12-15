// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/control/tests.rs
//! Controller behaviour against the scripted [`Fake`] port. Changes from
//! 0.40.x: the controller is built over a [`RunHost`] (here [`FakeHost`])
//! instead of Codeg's run service; "closed" is a host that is not ready;
//! the native probe and the enable/certificate actions no longer exist.
use super::*;
use crate::{
    api::{authenticated, AppState},
    tasks::runtime::tests::Fake,
    tasks::tasks_tests::{fixture, input, post, value},
};
use onehall_store::testing::fresh_disk_db;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct FakeDomain;
impl RunDomain for FakeDomain {
    fn cancel(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn populated(&self) -> std::io::Result<bool> {
        Ok(false)
    }
}
/// A host that can start runs (or says why it cannot).
#[derive(Default)]
pub(super) struct FakeHost {
    pub(super) unready: AtomicBool,
}
impl RunHost for FakeHost {
    fn create_domain(&self, _: &str) -> Result<Arc<dyn RunDomain>, HallError> {
        Ok(Arc::new(FakeDomain))
    }
    fn release(&self, _: &str) {}
    fn unready_reason(&self) -> Option<String> {
        self.unready
            .load(Ordering::SeqCst)
            .then(|| "adapters_not_installed".to_owned())
    }
    fn is_live(&self, _: &Binding) -> bool {
        true
    }
    fn coverage(&self) -> String {
        "fixture".into()
    }
}

pub(super) async fn setup(
    ready: bool,
) -> (
    tempfile::TempDir,
    Arc<Controller>,
    axum_test::TestServer,
    Arc<Fake>,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_disk_db(dir.path()).await;
    let fake = Arc::new(Fake::default());
    let host = Arc::new(FakeHost::default());
    host.unready.store(!ready, Ordering::SeqCst);
    let control = Controller::with_concurrency(db.conn.clone(), fake.clone(), Arc::default(), host, 1).unwrap();
    let state = Arc::new(AppState::new(db, dir.path().into()).with_control(Some(control.clone())));
    let router = authenticated(state, "hall-registry-test-only".into()).layer(axum::Extension(
        axum::extract::ConnectInfo("127.0.0.1:43210".parse::<std::net::SocketAddr>().unwrap()),
    ));
    let server = axum_test::TestServer::new(router).unwrap();
    (dir, control, server, fake)
}
/// A second controller over the same database, as after a restart.
pub(super) fn restarted(c: &Controller, fake: &Arc<Fake>) -> Arc<Controller> {
    let host = Arc::new(FakeHost::default());
    host.unready.store(true, Ordering::SeqCst);
    Controller::with_concurrency(c.co.database().clone(), fake.clone(), Arc::default(), host, 1).unwrap()
}
async fn action(s: &axum_test::TestServer, r: Value) -> Value {
    value(post(s, "hall_team_control", json!({"request":r})).await)
}
pub(super) async fn queued(s: &axum_test::TestServer, dir: &std::path::Path, name: &str) -> String {
    queued_for(s, dir, name, true).await
}
async fn queued_for(
    s: &axum_test::TestServer,
    dir: &std::path::Path,
    name: &str,
    allowed: bool,
) -> String {
    let (m, snap) = fixture(s, dir, name).await;
    let member = value(
        post(
            s,
            "hall_set_member_enabled",
            json!({"memberId":m["memberId"],"enabled":allowed}),
        )
        .await,
    );
    assert_eq!(member["enabled"], allowed);
    let id = value(post(s, "hall_create_task", input(&m, &snap)).await)["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let p = value(post(s, "hall_review_task", json!({"taskId":id})).await);
    value(post(s,"hall_approve_task",json!({"approval":{"taskId":id,"expectedRevision":1,"planHash":p["planHash"],"submissionId":uuid::Uuid::new_v4().to_string()}})).await);
    id
}
#[tokio::test]
async fn an_unready_host_rejects_forged_capability_before_claim_and_api_requires_auth() {
    let (dir, c, s, f) = setup(false).await;
    let id = queued(&s, dir.path(), "closed").await;
    assert_eq!(
        s.post("/api/hall_team_control")
            .json(&json!({"request":{"action":"state"}}))
            .await
            .status_code(),
        401
    );
    let ready = action(&s, json!({"action":"state"})).await;
    assert_eq!(ready["enabled"], false);
    assert_eq!(ready["nativeVerified"], false);
    assert_eq!(ready["reason"], "adapters_not_installed");
    assert_eq!(
        post(
            &s,
            "hall_team_control",
            json!({"request":{"action":"state","enabled":true}})
        )
        .await
        .status_code(),
        422
    );
    assert_eq!(
        post(
            &s,
            "hall_team_control",
            json!({"request":{"action":"enable","scope":{}}})
        )
        .await
        .status_code(),
        422
    );
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    assert!(!c.gate.allows(&id));
    assert_eq!(f.starts.load(Ordering::SeqCst), 0);
    let d = get_task(c.co.database(), id).await.unwrap();
    assert_eq!(d.attempts[0].status, "queued");
}
#[tokio::test]
async fn member_switch_off_blocks_dispatch_before_claim() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued_for(&s, dir.path(), "off", false).await;
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    assert_eq!(f.starts.load(Ordering::SeqCst), 0);
    let d = get_task(c.co.database(), id).await.unwrap();
    assert_eq!(d.task.status, "queued");
    assert_eq!(d.attempts[0].status, "queued");
}
#[tokio::test]
async fn authenticated_controls_dispatch_exact_task_cancel_recover_and_reopen_without_replay() {
    let (dir, c, s, f) = setup(true).await;
    let first = queued(&s, dir.path(), "first").await;
    let second = queued(&s, dir.path(), "second").await;
    let d = action(
        &s,
        json!({"action":"dispatch","task_id":second,"expected_revision":2}),
    )
    .await;
    assert_eq!(d["taskId"], second);
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        get_task(c.co.database(), first.clone())
            .await
            .unwrap()
            .task
            .status,
        "queued"
    );
    let replay = action(
        &s,
        json!({"action":"dispatch","task_id":second,"expected_revision":2}),
    )
    .await;
    assert_eq!(replay["taskId"], second);
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    let running = get_task(c.co.database(), second.clone()).await.unwrap();
    assert!(c.cancel(second.clone(), 2).await.is_err());
    let cancelled = action(
        &s,
        json!({"action":"cancel","task_id":second,"expected_revision":running.task.revision}),
    )
    .await;
    assert_eq!(cancelled["attempts"][0]["status"], "cancel_requested");
    action(&s, json!({"action":"refresh","task_id":second})).await;
    assert!(get_task(c.co.database(), second.clone())
        .await
        .unwrap()
        .attempts[0]
        .finished_at
        .is_none());
    assert!(c.dispatch(first.clone(), 2).await.is_err());
    {
        let mut state = c.state.lock().await;
        let a = state.active.get_mut(&second).unwrap();
        a.paused = true;
    }
    let before = c.recover(second.clone()).await.unwrap();
    assert_eq!(before.task.status, "interrupted");
    assert!(before.attempts[0].finished_at.is_none());
    f.exited.store(true, Ordering::SeqCst);
    let after = c.recover(second.clone()).await.unwrap();
    assert_eq!(after.task.status, "cancelled");
    assert!(after.attempts[0].finished_at.is_some());
    let fresh = restarted(&c, &f);
    assert!(!fresh.readiness().await.admission.enabled);
    assert!(fresh.recover(second).await.is_err());
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
}
#[test]
fn team_concurrency_defaults_to_five_and_ignores_out_of_range_values() {
    assert_eq!(concurrency_from(None), 5);
    assert_eq!(concurrency_from(Some(" 3 ")), 3);
    assert_eq!(concurrency_from(Some("1")), 1);
    for bad in ["0", "9", "-1", "two", ""] {
        assert_eq!(concurrency_from(Some(bad)), 5, "{bad}");
    }
}

#[tokio::test]
async fn local_human_resolution_requires_acknowledgement_and_is_idempotent() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "resolution").await;
    let running = c.dispatch(id.clone(), 2).await.unwrap();
    f.best_effort.store(true, Ordering::SeqCst);
    f.exited.store(true, Ordering::SeqCst);
    c.cancel(id.clone(), running.task.revision).await.unwrap();
    let paused = c.refresh(id.clone()).await.unwrap();
    assert_eq!(paused.runtimes[0].stage, "needs_review");
    let request = json!({"action":"resolve_best_effort","task_id":id,"expected_revision":paused.task.revision,"acknowledge_unverified_descendants":true});
    assert_eq!(
        s.post("/api/hall_team_control")
            .json(&json!({"request":request}))
            .await
            .status_code(),
        401
    );
    let mut missing_ack = request.clone();
    missing_ack
        .as_object_mut()
        .unwrap()
        .remove("acknowledge_unverified_descendants");
    assert_eq!(
        post(&s, "hall_team_control", json!({"request":missing_ack}))
            .await
            .status_code(),
        422
    );
    let mut no_ack = request.clone();
    no_ack["acknowledge_unverified_descendants"] = json!(false);
    assert_eq!(
        post(&s, "hall_team_control", json!({"request":no_ack}))
            .await
            .status_code(),
        403
    );
    let mut stale = request.clone();
    stale["expected_revision"] = json!(paused.task.revision - 1);
    assert_eq!(
        post(&s, "hall_team_control", json!({"request":stale}))
            .await
            .status_code(),
        403
    );
    let (first, repeat) = tokio::join!(action(&s, request.clone()), action(&s, request));
    assert_eq!(first["revision"], repeat["revision"]);
    assert_eq!(first["status"], "interrupted");
    assert_eq!(first["runtimes"][0]["stage"], "terminal");
    assert!(first["runtimes"][0]["exitConfirmedAt"].is_null());
    assert!(first["attempts"][0]["finishedAt"].is_null());
    assert_eq!(first["exitChecks"][0]["complete"], false);
    let result = get_task(c.co.database(), id).await.unwrap();
    assert_eq!(
        result
            .history
            .iter()
            .filter(|e| e.action == "human_best_effort_resolution")
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_start_recovery_is_reachable_without_active_binding() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "orphan").await;
    f.fail_start.store(true, Ordering::SeqCst);
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    let recovered = c.recover(id.clone()).await;
    assert!(
        recovered.is_ok(),
        "persistent recovery must not require active"
    );
    assert_eq!(recovered.unwrap().task.status, "interrupted");
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn orphan_action_is_denied_to_browser_even_with_local_peer() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "orphan-api").await;
    f.fail_start.store(true, Ordering::SeqCst);
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    let d = get_task(c.co.database(), id.clone()).await.unwrap();
    let r = json!({"action":"resolve_orphan", "task_id":id,
        "attempt_id":d.attempts.last().unwrap().attempt_id,
        "expected_revision":d.task.revision,
        "acknowledge_unverified_processes":true,"reason":"已在本机核查运行记录"});
    assert_eq!(
        s.post("/api/hall_team_control")
            .add_header("authorization", "Bearer hall-registry-test-only")
            .add_header("origin", "https://evil.invalid")
            .json(&json!({"request":r}))
            .await
            .status_code(),
        403
    );
}

#[tokio::test]
async fn orphan_api_checks_revision_attempt_and_exact_replay() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "orphan-api-contract").await;
    f.fail_start.store(true, Ordering::SeqCst);
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    let d = get_task(c.co.database(), id.clone()).await.unwrap();
    let request = json!({"action":"resolve_orphan","task_id":id,
        "attempt_id":d.attempts[0].attempt_id,"expected_revision":d.task.revision,
        "acknowledge_unverified_processes":true,"reason":"已在本机核查运行记录"});
    for (key, value, status) in [
        ("attempt_id", json!(uuid::Uuid::new_v4().to_string()), 409),
        ("expected_revision", json!(d.task.revision - 1), 409),
        ("acknowledge_unverified_processes", json!(false), 403),
        ("reason", json!("  "), 400),
    ] {
        let mut wrong = request.clone();
        wrong[key] = value;
        assert_eq!(
            post(&s, "hall_team_control", json!({"request":wrong}))
                .await
                .status_code(),
            status
        );
    }
    let first = action(&s, request.clone()).await;
    let repeat = action(&s, request.clone()).await;
    assert_eq!(first, repeat);
    assert_eq!(first["resolution"]["kind"], "operator_released");
    assert!(first["runtimes"][0]["exitConfirmedAt"].is_null());
    let mut changed = request;
    changed["reason"] = json!("different");
    assert_eq!(
        post(&s, "hall_team_control", json!({"request":changed}))
            .await
            .status_code(),
        409
    );
}

/// Files `task` as work an intake rule started, as the branch intake does.
async fn intake_run(db: &sea_orm::DatabaseConnection, task: &str) {
    use sea_orm::ConnectionTrait;
    for statement in [
        "INSERT INTO hall_branch_trust(issuer_id,name,credential_hash,enabled,revision,created_at,updated_at) VALUES('hq','HQ','x',1,1,'t','t')",
        "INSERT INTO hall_branch_inbox(issuer_id,dispatch_id,request_hash,member_ref,title,description,status,revision,created_at,updated_at) VALUES('hq','d','h','m','t','d','accepted',2,'t','t')",
        "INSERT INTO hall_branch_grant(grant_id,issuer_id,tier,auto_start,rules,max_running,enabled,revision,created_at,updated_at) VALUES('g','hq','workspace',1,'',2,1,1,'t','t')",
    ] {
        db.execute_unprepared(statement).await.unwrap();
    }
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Sqlite,
        "INSERT INTO hall_branch_grant_run(issuer_id,dispatch_id,grant_id,grant_revision,tier,task_id,state,reason,created_at,updated_at) VALUES('hq','d','g',1,'workspace',?,'started','','t','t')",
        vec![task.into()],
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn an_intake_run_whose_known_processes_all_exited_is_finished_on_macos() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "intake").await;
    let running = c.dispatch(id.clone(), 2).await.unwrap();
    intake_run(c.co.database(), &id).await;
    f.best_effort.store(true, Ordering::SeqCst);
    f.exited.store(true, Ordering::SeqCst);
    c.cancel(id.clone(), running.task.revision).await.unwrap();
    let done = c.refresh(id.clone()).await.unwrap();
    assert_eq!(done.runtimes[0].stage, "terminal");
    assert!(done.runtimes[0].exit_confirmed_at.is_some());
    assert_eq!(done.task.status, "cancelled");
}

#[tokio::test]
async fn a_failed_launch_of_intake_work_does_not_hold_its_workspace_on_macos() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued_by_intake(&s, c.co.database(), dir.path(), "intake-launch").await;
    f.best_effort.store(true, Ordering::SeqCst);
    f.exited.store(true, Ordering::SeqCst);
    // Fails after the agent was launched, like a dead adapter.
    f.fail_activate.store(true, Ordering::SeqCst);
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    let d = get_task(c.co.database(), id.clone()).await.unwrap();
    assert_eq!(d.runtimes[0].stage, "terminal");
    assert!(d.runtimes[0].exit_confirmed_at.is_some());
    assert_eq!(d.task.status, "failed");
}

#[tokio::test]
async fn recover_clears_a_parked_failed_launch_of_intake_work_on_macos() {
    let (dir, c, s, f) = setup(true).await;
    let id = queued(&s, dir.path(), "intake-parked").await;
    f.best_effort.store(true, Ordering::SeqCst);
    f.exited.store(true, Ordering::SeqCst);
    // Fails after the agent was launched, like a dead adapter.
    f.fail_activate.store(true, Ordering::SeqCst);
    assert!(c.dispatch(id.clone(), 2).await.is_err());
    // Parked as before the fix: not yet known as intake-rule work.
    let parked = get_task(c.co.database(), id.clone()).await.unwrap();
    assert_eq!(parked.runtimes[0].stage, "needs_review");
    intake_run(c.co.database(), &id).await;
    let recovered = c.recover(id.clone()).await.unwrap();
    assert_eq!(recovered.runtimes[0].stage, "terminal");
    assert!(recovered.runtimes[0].exit_confirmed_at.is_some());
}

/// Like `queued`, but filed by an intake rule before review, as the branch does.
async fn queued_by_intake(
    s: &axum_test::TestServer,
    db: &sea_orm::DatabaseConnection,
    dir: &std::path::Path,
    name: &str,
) -> String {
    let (m, snap) = fixture(s, dir, name).await;
    value(post(s, "hall_set_member_enabled", json!({"memberId":m["memberId"],"enabled":true})).await);
    let id = value(post(s, "hall_create_task", input(&m, &snap)).await)["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    intake_run(db, &id).await;
    let p = value(post(s, "hall_review_task", json!({"taskId":id})).await);
    value(post(s,"hall_approve_task",json!({"approval":{"taskId":id,"expectedRevision":1,"planHash":p["planHash"],"submissionId":uuid::Uuid::new_v4().to_string()}})).await);
    id
}

#[tokio::test]
async fn a_task_for_a_busy_member_waits_and_starts_when_the_slot_is_free() {
    let (dir, c, s, f) = setup(true).await;
    let first = queued(&s, dir.path(), "first").await;
    let second = queued(&s, dir.path(), "second").await;
    c.dispatch(second.clone(), 2).await.unwrap();
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    // The plain dispatch still refuses; the one the runner uses waits instead.
    assert!(c.dispatch(first.clone(), 2).await.is_err());
    let waiting = c.dispatch_when_free(first.clone(), 2).await.unwrap();
    assert_eq!(waiting.task.status, "queued");
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    // Stop the running one; its exit is confirmed, then the waiting one starts.
    let running = get_task(c.co.database(), second.clone()).await.unwrap();
    c.cancel(second.clone(), running.task.revision).await.unwrap();
    f.exited.store(true, Ordering::SeqCst);
    c.spawn_background();
    for _ in 0..100 {
        if f.starts.load(Ordering::SeqCst) == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(f.starts.load(Ordering::SeqCst), 2);
    let started = get_task(c.co.database(), first).await.unwrap();
    assert_ne!(started.task.status, "queued");
}

#[tokio::test]
async fn a_waiting_task_that_is_cancelled_never_starts() {
    let (dir, c, s, f) = setup(true).await;
    let first = queued(&s, dir.path(), "first").await;
    let second = queued(&s, dir.path(), "second").await;
    c.dispatch(second.clone(), 2).await.unwrap();
    c.dispatch_when_free(first.clone(), 2).await.unwrap();
    c.queue().cancel_queued(&first, 2).await.unwrap();
    let running = get_task(c.co.database(), second.clone()).await.unwrap();
    c.cancel(second, running.task.revision).await.unwrap();
    f.exited.store(true, Ordering::SeqCst);
    c.spawn_background();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    assert_eq!(get_task(c.co.database(), first).await.unwrap().task.status, "cancelled");
}

#[tokio::test]
async fn five_cross_children_of_one_default_worker_have_distinct_runtime_sessions() {
    use crate::cross::runner::{ControllerRunner, Runner};
    let (dir, original, api, fake) = setup(true).await;
    let control = Controller::with_concurrency(original.database().clone(), fake.clone(),
        Arc::default(), Arc::new(FakeHost::default()), 5).unwrap();
    let runner = ControllerRunner::new(control.clone());
    let (member, _) = fixture(&api, dir.path(), "receiver").await;
    let id = member["memberId"].as_str().unwrap();
    value(post(&api, "hall_set_member_enabled", json!({"memberId":id,"enabled":true})).await);
    assert_eq!(runner.default_worker().await.unwrap().as_deref(), Some(id));
    let mut sessions = std::collections::HashSet::new();
    let mut attempts = std::collections::HashSet::new();
    for _ in 0..5 {
        let task = runner.start_child(id, "并发验收", "返回当前任务的回执", "all").await.unwrap();
        let detail = get_task(control.database(), task).await.unwrap();
        assert_eq!(detail.task.status, "running");
        let run = detail.runtimes.last().unwrap();
        assert!(sessions.insert(run.external_session_id.as_deref().unwrap().to_owned()));
        assert!(attempts.insert(run.attempt_id.clone()));
    }
    assert_eq!(fake.starts.load(Ordering::SeqCst), 5);
}
