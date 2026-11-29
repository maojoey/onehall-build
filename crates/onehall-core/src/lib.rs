//! OneHall domain logic, moved from feat/hall `src-tauri/src/hall/`:
//! members, tasks, branches, exchange, team and peer. No process or ACP code
//! lives here; those meet the domain through traits (see
//! `tasks::runtime::port::RuntimePort`). [`api`] is the thin JSON command
//! surface the server mounts.

pub mod api;
pub mod branches;
pub mod codeg;
pub mod cross;
pub mod engine;
pub mod tasks;
pub mod fsutil;
pub mod legacy;
pub mod error;
pub mod exchange;
pub mod members;
pub mod permission;
pub mod peer;
pub mod presets;
pub mod remote;
pub mod team;

#[cfg(test)]
pub(crate) mod legacy_import_tests;

pub use error::{ErrorCode, HallError};
pub use onehall_store::{ids, time};

/// Result alias used across the domain.
pub type HallResult<T> = Result<T, HallError>;

/// Test-only alias so tests moved from Codeg keep their `crate::db::…` paths.
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) mod db {
    pub use onehall_store::{testing as test_helpers, Database};
    pub mod migration {
        pub use onehall_store::Migrator;
    }
    pub mod service {
        pub use onehall_store::service::*;
    }
}
