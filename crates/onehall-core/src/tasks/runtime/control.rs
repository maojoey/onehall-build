// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/control.rs
//! One boot-local owner for claims and bindings, used by the authenticated UI
//! controls and the intake worker. No JSON identity, resume-by-PID, automatic
//! replay or idle model wake-up. A dispatch needs the member switch, a current
//! human review and a run domain the host creates for this run.
//!
//! Standalone changes: the Controller no longer knows Codeg's run service or
//! connection manager. It is generic over [`RuntimePort`] (what runs the agent)
//! and [`RunHost`] (where a run's processes live). The Linux cgroup root and
//! the 15-minute native probe certificate are gone (decision record 3);
//! readiness is "the host says it can start a run".
use super::{
    admission::{AdmissionStatus, Gate, LaunchScope},
    port::RuntimePort,
    Binding, Coordinator, RunDomain,
};
use crate::{
    branches::{grant::Starter, puller::SessionHost},
    error::HallError,
    tasks::{
        get_task,
        queue::{Claim, QueueHost},
        review,
        store::{conflict, storage_error},
        TaskDetail,
    },
};
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde::Serialize;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Mutex, Notify};

/// Where the processes of a run live. The exec layer implements it; the same
/// object usually also implements [`RuntimePort`] and finds the domain again by
/// run id.
pub trait RunHost: Send + Sync {
    /// A fresh, empty run domain for `run`.
    fn create_domain(&self, run: &str) -> Result<Arc<dyn RunDomain>, HallError>;
    /// Forget a finished run's domain; harmless if processes remain.
    fn release(&self, run: &str);
    /// `None` when a run can start now, else why not (a stable reason code).
    fn unready_reason(&self) -> Option<String>;
    /// Whether the run of this binding still has a live agent connection.
    fn is_live(&self, binding: &Binding) -> bool;
    /// Which mechanism contains a run (goes into the readiness report).
    fn coverage(&self) -> String;
    /// Whether the mechanism covers descendants that leave the group.
    fn complete_descendant_coverage(&self) -> bool {
        false
    }
}

struct Active {
    claim: Claim,
    binding: Binding,
    queued_revision: i64,
    paused: bool,
    terminal: bool,
    cancel_revision: Option<i64>,
    resolution_revision: Option<i64>,
}
struct State {
    active: BTreeMap<String, Active>,
    /// Approved tasks that could not be claimed yet (their member is still
    /// winding down an earlier run, or every slot is busy), by queued
    /// revision. The background loop starts them as soon as they can run.
    waiting: BTreeMap<String, i64>,
}
enum Started {
    Running,
    /// Nothing was claimed: the task is still queued.
    Busy,
}
pub struct Controller {
    co: Arc<Coordinator>,
    gate: Arc<Gate>,
    host: Arc<dyn RunHost>,
    state: Mutex<State>,
    notify: Arc<Notify>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Readiness {
    #[serde(flatten)]
    pub admission: AdmissionStatus,
    pub platform: String,
    pub coverage: String,
    pub complete_descendant_coverage: bool,
    pub transport_ready: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub conversation_id: i32,
    pub connection_id: Option<String>,
    pub agent_type: String,
}
/// How many team runs may be live at once (independent cross-hall runs; one local
/// member always works serially). `ONEHALL_TEAM_CONCURRENCY`, 1-8, default 5.
fn team_concurrency() -> u16 {
    concurrency_from(std::env::var("ONEHALL_TEAM_CONCURRENCY").ok().as_deref())
}
fn concurrency_from(value: Option<&str>) -> u16 {
    value
        .and_then(|v| v.trim().parse().ok())
        .filter(|n| (1..=8).contains(n))
        .unwrap_or(5)
}
fn denied() -> HallError {
    HallError::permission_denied("No verified run domain or current reviewed task scope is available")
}
impl Controller {
    pub fn new(
        db: sea_orm::DatabaseConnection,
        port: Arc<dyn RuntimePort>,
        gate: Arc<Gate>,
        host: Arc<dyn RunHost>,
    ) -> Result<Arc<Self>, HallError> {
        Self::with_concurrency(db, port, gate, host, team_concurrency())
    }
    /// As [`Controller::new`] with an explicit number of concurrent runs.
    pub fn with_concurrency(
        db: sea_orm::DatabaseConnection,
        port: Arc<dyn RuntimePort>,
        gate: Arc<Gate>,
        host: Arc<dyn RunHost>,
        concurrency: u16,
    ) -> Result<Arc<Self>, HallError> {
        let queue = QueueHost::new(db, concurrency)?;
        Ok(Arc::new(Self {
            co: Arc::new(Coordinator::controlled(queue, port, gate.clone())),
            gate,
            host,
            state: Mutex::new(State { active: BTreeMap::new(), waiting: BTreeMap::new() }),
            notify: Arc::new(Notify::new()),
        }))
    }
    /// Host startup attaches the exchange once; without it tasks stay plain.
    pub fn attach_exchange(&self, exchange: crate::exchange::Exchange) {
        self.co.attach_exchange(exchange);
    }
    pub fn database(&self) -> &sea_orm::DatabaseConnection {
        self.co.database()
    }
    pub fn queue(&self) -> QueueHost {
        self.co.host.clone()
    }
    /// The service holds its maintenance barrier while calling this, so no
    /// rule, HTTP request or dispatch loop can submit new work afterward.
    pub async fn idle_for_update(&self) -> bool {
        let state = self.state.lock().await;
        state.waiting.is_empty() && state.active.values().all(|run| run.terminal)
    }
    pub async fn readiness(&self) -> Readiness {
        let reason = self.host.unready_reason();
        Readiness {
            admission: AdmissionStatus {
                enabled: reason.is_none(),
                native_verified: reason.is_none(),
                run_root: true,
                reason: reason.unwrap_or_else(|| "ready".into()),
            },
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            coverage: self.host.coverage(),
            complete_descendant_coverage: self.host.complete_descendant_coverage(),
            transport_ready: self.host.unready_reason().is_none(),
        }
    }
    fn release(&self, run: &str) {
        self.host.release(run);
    }
    async fn member_allowed(&self, member: &str) -> Result<bool, HallError> {
        let row = self
            .co
            .database()
            .query_one(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT enabled FROM hall_member WHERE member_id=?",
                vec![member.to_owned().into()],
            ))
            .await
            .map_err(storage_error)?;
        Ok(match row {
            Some(r) => r.try_get::<bool>("", "enabled").map_err(storage_error)?,
            None => false,
        })
    }
    /// Mints the one launch scope for this task in a fresh run domain.
    async fn admit(&self, task: &str) -> Result<(), HallError> {
        if let Some(reason) = self.host.unready_reason() {
            return Err(HallError::dependency_missing(format!(
                "Team execution is not ready: {reason}"
            )));
        }
        let plan = review::approved_plan(self.co.database(), task).await?;
        let run = uuid::Uuid::new_v4().to_string();
        let group = self.host.create_domain(&run)?;
        let admitted = self.gate.admit(
            task.into(),
            LaunchScope { hash: plan.plan_hash, run: run.clone(), group },
        );
        if admitted.is_err() {
            self.release(&run);
        }
        admitted
    }
    fn withdraw(&self, task: &str) {
        if let Some(scope) = self.gate.withdraw(task) {
            drop(scope.group);
            self.release(&scope.run);
        }
    }
    pub async fn dispatch(&self, task: String, revision: i64) -> Result<TaskDetail, HallError> {
        let mut s = self.state.lock().await;
        match self.try_start(&mut s, &task, revision).await? {
            Started::Running => {}
            Started::Busy => return Err(conflict()),
        }
        drop(s);
        get_task(self.co.database(), task).await
    }
    /// As [`Controller::dispatch`], but a task that cannot be claimed yet
    /// (its member is still winding down a stopped run, or every slot is
    /// busy) stays queued and is started when it can run. No error for that.
    pub async fn dispatch_when_free(&self, task: String, revision: i64) -> Result<TaskDetail, HallError> {
        super::timing::mark(&task, "queued");
        let mut s = self.state.lock().await;
        if let Started::Busy = self.try_start(&mut s, &task, revision).await? {
            tracing::info!(task = %task, "[hall] task waits for its member or a free slot");
            s.waiting.insert(task.clone(), revision);
            self.notify.notify_one();
        }
        drop(s);
        get_task(self.co.database(), task).await
    }
    async fn try_start(&self, s: &mut State, task: &str, revision: i64) -> Result<Started, HallError> {
        let task = task.to_owned();
        if let Some(a) = s.active.get(&task) {
            if a.queued_revision != revision {
                return Err(conflict());
            }
            return Ok(Started::Running);
        }
        let t = get_task(self.co.database(), task.clone()).await?;
        if t.task.revision != revision || t.task.status != "queued" {
            return Err(conflict());
        }
        if !self.member_allowed(&t.task.member_id).await? {
            return Err(HallError::permission_denied("Dispatch is switched off for this member"));
        }
        if !self.gate.allows(&task) {
            self.admit(&task).await?;
        }
        let dispatched = self.co.dispatch_task(&task).await;
        // A scope the port never consumed still owns an empty run domain.
        self.withdraw(&task);
        let Some((claim, binding)) = dispatched? else {
            return Ok(Started::Busy);
        };
        s.waiting.remove(&task);
        s.active.insert(
            task,
            Active {
                claim,
                binding,
                queued_revision: revision,
                paused: false,
                terminal: false,
                cancel_revision: None,
                resolution_revision: None,
            },
        );
        self.notify.notify_one();
        Ok(Started::Running)
    }
    /// Starts the waiting tasks that can run now; drops the ones that cannot
    /// any more (switched off, cancelled, changed).
    async fn start_waiting(&self, s: &mut State) {
        let waiting: Vec<(String, i64)> = s.waiting.iter().map(|(t, r)| (t.clone(), *r)).collect();
        for (task, revision) in waiting {
            match self.try_start(s, &task, revision).await {
                Ok(Started::Running) => {
                    s.waiting.remove(&task);
                }
                Ok(Started::Busy) => {}
                Err(e) => {
                    s.waiting.remove(&task);
                    tracing::warn!(task = %task, "[hall] a waiting task was not started: {}", e.message);
                    // Never leave an approved task waiting for a person who will not look.
                    let _ = self.co.host.cancel_queued(&task, revision).await;
                }
            }
        }
    }
    pub async fn cancel(&self, task: String, revision: i64) -> Result<TaskDetail, HallError> {
        let mut s = self.state.lock().await;
        let a = s.active.get_mut(&task).ok_or_else(denied)?;
        if a.cancel_revision != Some(revision) {
            self.co.cancel_at(&a.claim, &a.binding, Some(revision)).await?;
            a.cancel_revision = Some(revision);
        }
        self.notify.notify_one();
        drop(s);
        get_task(self.co.database(), task).await
    }
    /// Merge `text` into the turn that task is running now, never starting a
    /// new one. `false`: no live turn took it.
    pub async fn steer(&self, task: &str, text: &str) -> Result<bool, HallError> {
        let s = self.state.lock().await;
        let Some(a) = s.active.get(task).filter(|a| !a.terminal && !a.paused) else {
            return Ok(false);
        };
        self.co.steer(&a.binding, text).await
    }
    async fn pump(&self, task: &str, a: &mut Active) -> Result<(), HallError> {
        if a.terminal || a.paused {
            return Ok(());
        }
        if let Err(e) = self.co.poll_once(&a.claim, &a.binding).await {
            tracing::warn!(task, "[hall] reading run events failed: {}", e.message);
            a.paused = true;
            return Ok(());
        }
        let t = get_task(self.co.database(), task.into()).await?;
        let stage = t.runtimes.last().map(|r| r.stage.as_str());
        if matches!(stage, Some("finishing" | "cancel_requested")) {
            let _ = self.co.confirm_exit(&a.claim, &a.binding).await?;
        }
        let t = get_task(self.co.database(), task.into()).await?;
        a.terminal = t.runtimes.last().is_some_and(|r| r.stage == "terminal");
        a.paused = t.runtimes.last().is_some_and(|r| r.stage == "needs_review");
        if a.terminal {
            super::timing::mark(task, "done");
            self.release(a.binding.run_id());
        }
        Ok(())
    }
    pub async fn refresh(&self, task: String) -> Result<TaskDetail, HallError> {
        let mut s = self.state.lock().await;
        if let Some(a) = s.active.get_mut(&task) {
            self.pump(&task, a).await?;
        }
        drop(s);
        get_task(self.co.database(), task).await
    }
    pub async fn session(&self, task: String) -> Result<SessionView, HallError> {
        let s = self.state.lock().await;
        let d = get_task(self.co.database(), task.clone()).await?;
        let id = d.attempts.last().and_then(|a| a.conversation_id).ok_or_else(denied)?;
        let connection = s
            .active
            .get(&task)
            .filter(|a| !a.terminal && self.host.is_live(&a.binding))
            .map(|a| a.binding.connection_id().to_owned());
        let engine = self
            .co
            .database()
            .query_one(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT engine FROM hall_member WHERE member_id=?",
                vec![d.task.member_id.clone().into()],
            ))
            .await
            .map_err(storage_error)?
            .ok_or_else(denied)?
            .try_get::<String>("", "engine")
            .map_err(storage_error)?;
        Ok(SessionView { conversation_id: id, connection_id: connection, agent_type: engine })
    }
    pub async fn recover(&self, task: String) -> Result<TaskDetail, HallError> {
        let mut s = self.state.lock().await;
        if !s.active.contains_key(&task) {
            drop(s);
            // The API must work even if the boot background sweep has not run.
            self.co.host.reconcile_previous_boots().await?;
            return self.co.recover_persisted(&task).await;
        }
        let a = s.active.get_mut(&task).filter(|a| a.paused && !a.terminal).ok_or_else(denied)?;
        let before = get_task(self.co.database(), task.clone()).await?;
        if !before.runtimes.last().is_some_and(|r| r.stage == "needs_review") {
            self.co.needs_review(&a.claim).await?;
        }
        if self.co.recover_exit(&a.claim, &a.binding).await? {
            a.terminal = true;
            self.release(a.binding.run_id());
        }
        drop(s);
        get_task(self.co.database(), task).await
    }
    /// Host-only call after validating a loopback peer.
    pub async fn resolve_orphan(
        &self,
        task: String,
        attempt: String,
        revision: i64,
        ack: bool,
        reason: String,
    ) -> Result<TaskDetail, HallError> {
        let mut state = self.state.lock().await;
        let detail = self.co.resolve_orphan(&task, &attempt, revision, ack, &reason).await?;
        if let Some(active) = state.active.get_mut(&task) {
            active.terminal = true;
            active.paused = true;
            self.release(active.binding.run_id());
        }
        Ok(detail)
    }
    /// Local authenticated UI action; never exposed by team/model tools.
    pub async fn resolve_best_effort(
        &self,
        task: String,
        expected_revision: i64,
        acknowledge_unverified_descendants: bool,
    ) -> Result<TaskDetail, HallError> {
        if !acknowledge_unverified_descendants {
            return Err(denied());
        }
        let mut state = self.state.lock().await;
        let active = state.active.get_mut(&task).ok_or_else(denied)?;
        if active.resolution_revision == Some(expected_revision) {
            return get_task(self.co.database(), task).await;
        }
        if !active.paused || active.terminal {
            return Err(denied());
        }
        self.co.resolve_best_effort(&active.claim, &active.binding, expected_revision).await?;
        active.terminal = true;
        active.resolution_revision = Some(expected_revision);
        self.release(active.binding.run_id());
        drop(state);
        get_task(self.co.database(), task).await
    }

    /// Tasks that an earlier boot left in `needs_review`: interrupted, and
    /// nobody has confirmed that their processes are gone.
    pub async fn orphans(&self) -> Result<Vec<String>, HallError> {
        let rows = self
            .co
            .database()
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT t.task_id FROM hall_task t JOIN hall_task_attempt a ON a.task_id=t.task_id \
                 JOIN hall_task_runtime r ON r.attempt_id=a.attempt_id WHERE t.status='interrupted' \
                 AND r.stage='needs_review' AND r.exit_confirmed_at IS NULL \
                 AND a.attempt_number=(SELECT MAX(attempt_number) FROM hall_task_attempt WHERE task_id=t.task_id) \
                 ORDER BY t.updated_at",
            ))
            .await
            .map_err(storage_error)?;
        rows.iter().map(|r| r.try_get::<String>("", "task_id").map_err(storage_error)).collect()
    }
    /// After a restart: for every orphan the port can prove gone (or can stop
    /// safely, by process identity), confirm the exit so the member is free.
    /// Whatever it cannot prove stays in `needs_review` for the owner. The
    /// tasks stay interrupted; nothing is run again.
    pub async fn recover_orphans(&self) -> usize {
        let Ok(tasks) = self.orphans().await else { return 0 };
        let mut freed = 0;
        for task in tasks {
            match self.co.recover_persisted(&task).await {
                Ok(d) if d.runtimes.last().is_some_and(|r| r.stage != "needs_review") => {
                    tracing::info!(task = %task, "[hall] an interrupted run was confirmed gone; the member is free");
                    freed += 1;
                }
                Ok(_) => tracing::info!(task = %task, "[hall] an interrupted run could not be confirmed gone; it waits for the owner"),
                Err(e) => tracing::warn!(task = %task, "[hall] checking an interrupted run failed: {}", e.message),
            }
        }
        freed
    }

    /// Fences old boots, then pumps live runs while any exists. No work or
    /// model wake-up while idle.
    pub fn spawn_background(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let notify = self.notify.clone();
        tokio::spawn(async move {
            if let Some(c) = weak.upgrade() {
                if c.co.host.reconcile_previous_boots().await.is_err() {
                    return;
                }
                c.recover_orphans().await;
            }
            loop {
                notify.notified().await;
                loop {
                    let Some(c) = weak.upgrade() else { return };
                    let mut s = c.state.lock().await;
                    for (id, a) in &mut s.active {
                        if !a.terminal && !a.paused {
                            if let Err(e) = c.pump(id, a).await {
                                tracing::warn!(task = %id, "[hall] pumping run failed: {}", e.message);
                                let _ = c.co.needs_review(&a.claim).await;
                                a.paused = true;
                            }
                        }
                    }
                    c.start_waiting(&mut s).await;
                    let running = !s.waiting.is_empty() || s.active.values().any(|a| !a.terminal && !a.paused);
                    drop(s);
                    drop(c);
                    if !running {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
            }
        });
    }
}

/// The intake worker starts approved rule tasks through the Controller.
#[async_trait]
impl Starter for Controller {
    async fn start(&self, task_id: String, queued_revision: i64) -> Result<(), HallError> {
        self.dispatch(task_id, queued_revision).await.map(drop)
    }
}

/// The puller cancels a task a sender withdrew.
#[async_trait]
impl SessionHost for Controller {
    async fn cancel(&self, task_id: &str) -> Result<bool, HallError> {
        let running = {
            let s = self.state.lock().await;
            s.active.get(task_id).is_some_and(|a| !a.terminal)
        };
        if !running {
            return Ok(false);
        }
        let revision = get_task(self.co.database(), task_id.to_owned()).await?.task.revision;
        Controller::cancel(self, task_id.to_owned(), revision).await.map(|_| true)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod recovery_tests;
