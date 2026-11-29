// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/port.rs (trait only)
//! The boundary between the task lifecycle and whatever runs an agent.
//!
//! Standalone P2 keeps only the trait. 0.40.x's `CliPort` drove Codeg's
//! `ConnectionManager`/`CliRunService`; onehall-exec implements this trait in
//! P3 (launch env from `members::launch`, tier from `members::launch::tier_launch`,
//! intake rules from `branches::grant`).
use super::{
    AbortStatus, Binding, ExitEvidence, ExitObservation, RunPlan, RuntimeEvent, StartIdentity,
};
use crate::error::HallError;
use async_trait::async_trait;

#[async_trait]
pub trait RuntimePort: Send + Sync {
    /// Host-only preflight; no subprocess or model side effects.
    async fn validate_start(&self, _: &RunPlan) -> Result<(), HallError> {
        Ok(())
    }
    /// Cleanup by host-issued run even if no Binding was returned.
    async fn abort_start(&self, _: &StartIdentity) -> Result<AbortStatus, HallError> {
        Ok(AbortStatus::ExitUnverified)
    }
    /// A missing in-memory domain after reboot is never proof of no process.
    async fn recover_start(&self, _: &StartIdentity) -> Result<AbortStatus, HallError> {
        Ok(AbortStatus::ExitUnverified)
    }
    async fn start_observation(&self, _: &StartIdentity) -> Option<ExitObservation> {
        None
    }
    fn revoke_run(&self, _: &str) {}
    /// Reservation must have no agent/process side effects.
    async fn reserve(&self) -> Result<String, HallError>;
    async fn reserve_for(&self, _: &RunPlan) -> Result<String, HallError> {
        self.reserve().await
    }
    async fn start(&self, run: &str, plan: &RunPlan) -> Result<Binding, HallError>;
    async fn activate(&self, _: &Binding) -> Result<(), HallError> {
        Ok(())
    }
    async fn cancel(&self, b: &Binding) -> Result<(), HallError>;
    async fn events(
        &self,
        b: &Binding,
        after: u64,
    ) -> Result<Vec<(u64, RuntimeEvent)>, HallError>;
    async fn confirm_exit(&self, b: &Binding) -> Result<Option<ExitEvidence>, HallError>;
    async fn exit_observation(&self, _: &Binding) -> Option<ExitObservation> {
        None
    }
    fn revoke(&self, _: &Binding) {}
    /// Merge `text` into the turn that is running now. `Ok(false)`: this port
    /// cannot, or no turn is running; nothing was sent.
    async fn steer(&self, _: &Binding, _text: &str) -> Result<bool, HallError> {
        Ok(false)
    }
}
