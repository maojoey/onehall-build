// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/mod.rs
//! Closed production admission; real execution core reused behind an injectable
//! port. Test fixtures alone exercise the lifecycle until B10/capability gates.
pub mod authority;
mod lifecycle;
pub mod port;
mod types;
pub use control::{Controller, Readiness, RunHost, SessionView};
pub use lifecycle::Coordinator;
pub use types::{
    Binding, ExitEvidence, Outcome, RunPlan, RuntimeEvent, RuntimeObservation, StoredResult,
    RESULT_NEEDS_OWNER, RESULT_STOPPED_BY_SENDER, RESULT_TIMED_OUT,
};
#[cfg(test)]
pub(crate) mod tests;

pub(crate) mod exit;
pub use exit::{ExitObservation, RunDomain};

pub mod admission;
pub mod control;
pub mod control_api;
pub mod timing;
// The process side of `exit` (process groups, job objects) lives in onehall-exec.

pub(crate) mod start_recovery;
pub use start_recovery::{AbortStatus, Resolution, StartIdentity, StartObservation};
