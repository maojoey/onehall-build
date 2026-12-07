//! Migrations moved from feat/hall `src-tauri/src/hall/**/…migration.rs`.
//! Names are unchanged, so a 0.40.x database and this one agree on what each
//! name means; the legacy importer relies on that.
pub mod execution_snapshot;
pub mod member;
pub mod member_project;
pub mod team_ledger;
pub mod team_queue;
pub mod team_runtime;
pub mod team_mailbox;
pub mod team_exit_evidence;
pub mod team_launch_review;
pub mod team_task_issue;
pub mod branches;
pub mod branch_dispatch;
pub mod branch_inbox;
pub mod branch_trust;
pub mod branch_task_binding;
pub mod branch_dispatch_link;
pub mod start_recovery;
pub mod exchange_core;
pub mod exchange_protocol;
pub mod branch_grant;
pub mod branch_pull;
pub mod pull_turn;
pub mod peer_dispatch;
pub mod grant_read_owner;
pub mod cross;
pub mod cross_ids;
pub mod transfer;
pub mod dispatch_origin;
