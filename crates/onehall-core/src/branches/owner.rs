// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/owner.rs (ids only)
//! Read-only borrowing of the owner's own conversations.
//!
//! Standalone P2: 0.40.x read Codeg's `conversation` table and parsed the
//! transcript with Codeg's session parsers. OneHall has neither yet, so this
//! fails closed: the list is empty and every read is "not found" (which says
//! nothing about what exists). Restoring it is P3 work (a transcript source
//! owned by onehall-exec); the rule column `read_owner_sessions` is kept.
use crate::error::HallError;
use sea_orm::DatabaseConnection;
use serde_json::{json, Value};

pub const PREFIX: &str = "owner:";

pub fn is_owner_id(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// What a sender may do with an owner session id, said once.
pub fn read_only() -> HallError {
    HallError::invalid_input("The owner's own sessions can only be read")
}

pub async fn list(
    _db: &DatabaseConnection,
    _issuer: &str,
    _limit: i64,
    _offset: i64,
) -> Result<Value, HallError> {
    Ok(json!({ "sessions": [], "nextCursor": null }))
}

pub async fn read(
    _db: &DatabaseConnection,
    _issuer: &str,
    _session_id: &str,
    _limit: i64,
    _offset: i64,
) -> Result<Value, HallError> {
    Err(HallError::not_found("Session not found"))
}
