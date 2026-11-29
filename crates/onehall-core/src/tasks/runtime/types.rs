// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/types.rs
use crate::members::LaunchProfile;
use chrono::{DateTime, Utc};
use sea_orm::FromQueryResult;
use serde::Serialize;
use std::collections::BTreeMap;

// Internal only: no Debug/Serialize/Deserialize of profiles, claims or bindings.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ExecutionOwner {
    pub(super) member: String,
    pub(super) task: String,
    pub(super) attempt: String,
    pub(super) snapshot: String,
    pub(super) claim: String,
    pub(super) epoch: String,
}
impl ExecutionOwner {
    pub(crate) fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(
                    &self.member,
                    &self.task,
                    &self.attempt,
                    &self.snapshot,
                    &self.claim,
                    &self.epoch
                ))
                .expect("string tuple")
            )
        )
    }
}
pub struct RunPlan {
    pub(super) owner: ExecutionOwner,
    pub(super) profile: LaunchProfile,
    pub(super) task_id: String,
    pub(super) attempt_id: String,
    pub(super) snapshot_id: String,
    pub(super) description: String,
}
impl RunPlan {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
    pub fn cwd(&self) -> &str {
        &self.profile.cwd
    }
    pub fn member_id(&self) -> &str {
        &self.profile.member_id
    }
    pub fn mode(&self) -> &str {
        &self.profile.mode
    }
    pub fn engine(&self) -> &str {
        &self.profile.engine
    }
    pub fn options(&self) -> &BTreeMap<String, String> {
        &self.profile.config
    }
    pub fn launch_profile(&self) -> &LaunchProfile {
        &self.profile
    }
    pub fn attempt_id(&self) -> &str {
        &self.attempt_id
    }
    /// What `ExitObservation::scope_hash` must equal for this run.
    pub fn owner_digest(&self) -> String {
        self.owner.digest()
    }
    pub fn snapshot_id(&self) -> &str {
        &self.snapshot_id
    }
    /// Whether `binding` was issued for this very plan.
    pub fn owns(&self, binding: &Binding) -> bool {
        self.owner == binding.owner
    }
    pub fn prompt(&self) -> String {
        format!("{}\n\n{}", self.description, self.profile.brief)
    }
}
pub struct Binding {
    pub(super) owner: ExecutionOwner,
    pub(super) lease_id: String,
    pub(super) run_id: String,
    pub(super) connection_id: String,
    pub(super) conversation_id: i32,
    pub(super) external_session_id: String,
    pub(super) started_at: DateTime<Utc>,
}
impl Binding {
    /// Only the runtime adapter that started the run for `plan` issues this.
    pub fn new(
        plan: &RunPlan,
        lease_id: String,
        run_id: String,
        connection_id: String,
        conversation_id: i32,
        external_session_id: String,
    ) -> Self {
        Self {
            owner: plan.owner.clone(),
            lease_id,
            run_id,
            connection_id,
            conversation_id,
            external_session_id,
            started_at: Utc::now(),
        }
    }
    pub fn conversation_id(&self) -> i32 {
        self.conversation_id
    }
    pub fn external_session_id(&self) -> &str {
        &self.external_session_id
    }
    pub fn task_id(&self) -> &str {
        &self.owner.task
    }
    pub fn attempt_id(&self) -> &str {
        &self.owner.attempt
    }
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }
}
/// Only a runtime adapter that owns and verified the target may construct this.
/// A CLI result/cancel acknowledgment never constructs one.
pub struct ExitEvidence {
    pub(super) owner: ExecutionOwner,
    pub(super) lease_id: String,
    pub(super) run_id: String,
    pub(super) connection_id: String,
    pub(super) confirmed_at: DateTime<Utc>,
}

impl ExitEvidence {
    /// Only a runtime adapter that proved the run's processes are gone.
    pub fn new(b: &Binding, confirmed_at: DateTime<Utc>) -> Self {
        Self {
            owner: b.owner.clone(),
            lease_id: b.lease_id.clone(),
            run_id: b.run_id.clone(),
            connection_id: b.connection_id.clone(),
            confirmed_at,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuntimeEvent {
    /// Advance the durable cursor for non-lifecycle CLI events without fake progress.
    Observed,
    WaitingInput {
        key: String,
        waiting: bool,
    },
    Result {
        outcome: Outcome,
        body: String,
    },
    CancelAcknowledged,
}
#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
    Rejected,
}
impl Outcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
        }
    }
}
#[derive(Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct StoredResult {
    pub result_id: String,
    pub attempt_id: String,
    pub outcome: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}
#[derive(Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeObservation {
    pub attempt_id: String,
    pub stage: String,
    pub runtime_kind: String,
    pub intent_at: DateTime<Utc>,
    pub cancel_requested_at: Option<DateTime<Utc>>,
    pub cancel_ack_at: Option<DateTime<Utc>>,
    pub exit_confirmed_at: Option<DateTime<Utc>>,
    /// The agent's own session id: the id of its session file in `~/.claude`
    /// or `~/.codex`, which a stock Codeg reads too (`codeg://session/<id>`).
    pub external_session_id: Option<String>,
    /// The member's engine, which is Codeg's agent type (`claude_code`, `codex`).
    pub agent: Option<String>,
}
#[derive(FromQueryResult)]
pub(super) struct RuntimeRow {
    pub attempt_id: String,
    pub claim_id: String,
    pub member_id: String,
    pub snapshot_id: String,
    pub stage: String,
    pub run_id: Option<String>,
    pub connection_id: Option<String>,
    pub conversation_id: Option<i32>,
    pub external_session_id: Option<String>,
    pub last_sequence: i64,
    pub last_digest: Option<String>,
    pub cancel_requested_at: Option<DateTime<Utc>>,
}

/// A failed result whose body starts with this was stopped by the run's total
/// time limit. The task status stays `failed` (the status set is closed by
/// the schema); this marker is how a reader tells a timeout from other
/// failures. A timed-out run is never started again by itself.
pub const RESULT_TIMED_OUT: &str = "超时：";
/// A failed result that starts with this ended because a person has to act
/// (an approval card or a question nothing could answer).
pub const RESULT_NEEDS_OWNER: &str = "等待主人：";
/// A failed result that starts with this was stopped by the sender who
/// dispatched the work (cross-hall cancel).
pub const RESULT_STOPPED_BY_SENDER: &str = "已被发出方停止";
