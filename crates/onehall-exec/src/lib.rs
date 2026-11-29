//! OneHall execution layer (P3): managed adapters (claude-agent-acp,
//! codex-acp), the ACP client, process isolation, the two permission tiers,
//! prompt de-duplication and Codex cancel. It implements
//! `onehall_core::tasks::runtime::port::RuntimePort`.
pub mod adapters;
pub mod process;
pub mod acp;
pub mod codex_cancel;
pub mod compat;
pub mod permissions;
pub mod session;
pub mod turn_end;
pub mod launch;
pub mod runtime;
