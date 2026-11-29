// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/exchange/mod.rs
//! Host-only file exchange core. HTTP and model tools belong to later packages.
//! Standalone: `desktop_transfer` (the operator window's byte adapter) is not
//! ported yet; it belongs with the desktop/web shell.
mod files;
pub mod manifest;
pub mod api;
pub mod review;
pub(crate) mod runtime;
pub mod service;
mod store;
mod types;
pub use store::{
    DispatchBinding, DispatchInput, Exchange, MaterializedAttempt, OutputTarget, PreparedArtifact, ReceivedArtifact,
    ReceivedInput, SealPreparation,
};
pub use types::*;
#[cfg(test)]
mod tests;
