//! What the engine needs from the task system: start a run for a member, look
//! at it, stop it, merge text into it. [`ControllerRunner`] is the real one;
//! tests use a fake.
use crate::{
    error::HallError,
    tasks::{
        create_task,
        review::{self, Approval},
        runtime::{Controller, RESULT_NEEDS_OWNER, RESULT_TIMED_OUT},
        CreateTaskDraft, TaskPurpose,
    },
};
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Done,
    Failed,
    TimedOut,
    NeedsOwner,
    Cancelled,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    Ended { end: End, text: String },
}

#[async_trait]
pub trait Runner: Send + Sync {
    /// The hall head's member id, when one is bound.
    async fn head(&self) -> Result<Option<String>, HallError>;
    async fn default_worker(&self) -> Result<Option<String>, HallError> { self.head().await }
    /// Starts a run held to `tier` (`all` or `workspace`); returns the task id.
    /// A member that cannot honour the tier is refused, never run wider.
    async fn start(&self, member_id: &str, title: &str, prompt: &str, tier: &str) -> Result<String, HallError>;
    async fn start_child(&self, member: &str, title: &str, prompt: &str, tier: &str) -> Result<String, HallError> {
        self.start(member, title, prompt, tier).await
    }
    async fn state(&self, task_id: &str) -> Result<RunState, HallError>;
    /// Ends the run and its whole process group.
    async fn cancel(&self, task_id: &str) -> Result<(), HallError>;
    /// Whether an earlier run of this member is still winding down. A run is
    /// never started on top of one.
    async fn member_busy(&self, _member_id: &str) -> Result<bool, HallError> {
        Ok(false)
    }
    /// Merges text into the running turn; `false` when nothing took it.
    async fn steer(&self, task_id: &str, text: &str) -> Result<bool, HallError>;
}

pub struct ControllerRunner {
    control: Arc<Controller>,
}
impl ControllerRunner {
    pub fn new(control: Arc<Controller>) -> Arc<Self> {
        Arc::new(Self { control })
    }
    async fn one(&self, q: &str, v: &str) -> Result<Option<String>, HallError> {
        let row = self
            .control
            .database()
            .query_one(Statement::from_sql_and_values(DbBackend::Sqlite, q, vec![v.into()]))
            .await
            .map_err(super::store::storage)?;
        Ok(row.and_then(|r| r.try_get::<String>("", "v").ok()))
    }
    async fn start_task(&self, member_id: &str, title: &str, prompt: &str, tier: &str, cross_child: bool) -> Result<String, HallError> {
        let db = self.control.database();
        // Refuse before anything is created: the tier is enforced here, at the
        // receiving hall, whatever the sender asked for.
        let engine = self.one("SELECT engine AS v FROM hall_member WHERE member_id=?", member_id).await?.unwrap_or_default();
        crate::members::launch::tier_mode(&engine, tier)?;
        let snapshot = self
            .one(
                "SELECT snapshot_id AS v FROM hall_execution_snapshot WHERE member_id=? ORDER BY created_at DESC, rowid DESC LIMIT 1",
                member_id,
            )
            .await?
            .ok_or_else(|| HallError::configuration_missing("That member has no saved execution snapshot"))?;
        let task = create_task(
            db,
            CreateTaskDraft {
                submission_id: uuid::Uuid::new_v4().to_string(),
                member_id: member_id.to_owned(),
                snapshot_id: snapshot,
                project_id: None,
                purpose: TaskPurpose::Work,
                title: title.chars().take(120).collect(),
                description: prompt.to_owned(),
            },
        )
        .await?;
        if cross_child {
            db.execute(Statement::from_sql_and_values(DbBackend::Sqlite,
                "UPDATE hall_task SET cross_child=1 WHERE task_id=?", vec![task.task_id.clone().into()]
            )).await.map_err(super::store::storage)?;
        }
        if tier != "all" {
            // The plan reads it, so it is on record before the review.
            db.execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO hall_cross_run_tier(task_id,tier) VALUES(?,?)",
                vec![task.task_id.clone().into(), tier.into()],
            ))
            .await
            .map_err(super::store::storage)?;
        }
        let plan = review::preview(db, &task.task_id).await?;
        let receipt = review::approve(
            db,
            Approval {
                task_id: task.task_id.clone(),
                expected_revision: task.revision,
                plan_hash: plan.plan_hash,
                submission_id: uuid::Uuid::new_v4().to_string(),
            },
        )
        .await?;
        if let Err(e) = self.control.dispatch_when_free(task.task_id.clone(), receipt.task_revision).await {
            // Never leave an approved task waiting for a person who will not look.
            let _ = self.control.queue().cancel_queued(&task.task_id, receipt.task_revision).await;
            return Err(e);
        }
        Ok(task.task_id)
    }
}

#[async_trait]
impl Runner for ControllerRunner {
    async fn head(&self) -> Result<Option<String>, HallError> {
        self.one("SELECT member_id AS v FROM hall_role_binding WHERE role=?", "pm").await
    }

    async fn default_worker(&self) -> Result<Option<String>, HallError> {
        super::store::default_worker(self.control.database()).await
    }

    async fn start(&self, member: &str, title: &str, prompt: &str, tier: &str) -> Result<String, HallError> {
        self.start_task(member, title, prompt, tier, false).await
    }
    async fn start_child(&self, member: &str, title: &str, prompt: &str, tier: &str) -> Result<String, HallError> {
        self.start_task(member, title, prompt, tier, true).await
    }
    async fn state(&self, task_id: &str) -> Result<RunState, HallError> {
        let d = self.control.refresh(task_id.to_owned()).await?;
        let body = d.results.last().map(|r| r.body.clone()).unwrap_or_default();
        let ended = |end: End, text: String| Ok(RunState::Ended { end, text });
        match d.task.status.as_str() {
            "succeeded" => ended(End::Done, body),
            "cancelled" => ended(End::Cancelled, body),
            "interrupted" => ended(End::Interrupted, body),
            "failed" if body.starts_with(RESULT_TIMED_OUT) => ended(End::TimedOut, body),
            "failed" if body.starts_with(RESULT_NEEDS_OWNER) => ended(End::NeedsOwner, body),
            "failed" => ended(End::Failed, body),
            _ => Ok(RunState::Running),
        }
    }

    async fn cancel(&self, task_id: &str) -> Result<(), HallError> {
        let d = crate::tasks::get_task(self.control.database(), task_id.to_owned()).await?;
        match d.task.status.as_str() {
            "queued" => self.control.queue().cancel_queued(task_id, d.task.revision).await,
            "running" | "awaiting_permission" => {
                self.control.cancel(task_id.to_owned(), d.task.revision).await.map(drop)
            }
            _ => Ok(()),
        }
    }

    async fn member_busy(&self, member_id: &str) -> Result<bool, HallError> {
        Ok(self
            .one(
                "SELECT task_id AS v FROM hall_task WHERE member_id=? AND cross_child=0 AND status IN ('queued','running','awaiting_permission') LIMIT 1",
                member_id,
            )
            .await?
            .is_some())
    }

    async fn steer(&self, task_id: &str, text: &str) -> Result<bool, HallError> {
        self.control.steer(task_id, text).await
    }
}
