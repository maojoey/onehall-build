//! A small ACP (Agent Client Protocol) client over a child's stdio.
//!
//! Only what OneHall needs: `initialize`, `session/new|load|resume|fork`,
//! `session/prompt`, `session/cancel`, the permission request, the question
//! (`elicitation/create`), session modes and options. No terminal or file
//! hosting is offered: the agent runs its own tools inside its own process,
//! which is what the process group isolates.
//!
//! Wire messages are checked against `agent-client-protocol-schema` 1.12 (the
//! crate under `agent-client-protocol` 3.4) and against the real
//! claude-agent-acp 0.111.0 and codex-acp 2.11.0.
pub mod client;
pub mod rpc;

pub use client::{
    AcpClient, ClientHandler, ConfigOption, ConfigValue, ElicitationReply, PermissionOption,
    PermissionReply, PermissionRequest, SessionSetup, SteerOutcome, StopReason,
};
pub use rpc::{Rpc, RpcError};

#[cfg(test)]
mod tests;
