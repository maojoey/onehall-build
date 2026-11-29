// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/exit/mod.rs (ExitObservation only)
//! What the lifecycle needs from exit observation. The observers themselves
//! (Linux cgroup v2, Windows job object, macOS process group) and the probes
//! are process code and move to onehall-exec in P3.
use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Serialize, serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExitObservation {
    pub attempt_id: String,
    pub lease_id: String,
    pub scope_hash: String,
    pub root_birth_hash: Option<String>,
    pub root_reaped: bool,
    pub known_processes: usize,
    pub known_reaped: usize,
    pub pending_spawns: usize,
    pub coverage: String,
    pub complete: bool,
    pub reason: String,
    pub observed_at: DateTime<Utc>,
}
impl ExitObservation {
    /// macOS sees only the processes that stayed in the run's process group.
    /// True when every process the run knew of has exited and none is being
    /// started; descendants that left the group stay unconfirmed.
    pub fn macos_known_exited(&self) -> bool {
        self.coverage == "macos_process_group_best_effort"
            && self.reason == "descendant_coverage_unconfirmed"
            && self.root_reaped
            && self.known_reaped == self.known_processes
            && self.pending_spawns == 0
    }
}

/// A host-created run domain (0.40.x `exit::platform::Group`): every process
/// of one run lives in it, so it can be cancelled and checked as a whole.
/// P3 contract: onehall-exec implements it per platform.
pub trait RunDomain: Send + Sync {
    fn cancel(&self) -> std::io::Result<()>;
    fn populated(&self) -> std::io::Result<bool>;
}
