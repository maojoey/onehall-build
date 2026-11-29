//! ID types shared by every OneHall crate.
//!
//! Text IDs are lowercase hyphenated UUID v4 strings, stored as SQLite TEXT.
//! Row IDs of the tables that came from Codeg (projects, presets, remote
//! connections) and Codeg conversation references stay `i32`.
//!
//! These are aliases, not newtypes: the moved 0.40.x code passes plain
//! `String`s through SQL and JSON, and the wire format must not change.
//! Turning the important ones into newtypes is left for later.

pub type MemberId = String;
pub type SnapshotId = String;
pub type TaskId = String;
pub type AttemptId = String;
pub type RunId = String;
pub type BranchId = String;
pub type DispatchId = String;
pub type IssuerId = String;
pub type GrantId = String;

/// `folder.id` (a project root).
pub type ProjectId = i32;
/// `remote_workspace_connection.id`.
pub type ConnectionRowId = i32;
/// A Codeg conversation id, kept only as a reference.
pub type ConversationRef = i32;

/// A fresh random ID.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Whether `raw` is a UUID in any accepted form.
pub fn is_id(raw: &str) -> bool {
    uuid::Uuid::parse_str(raw).is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn new_ids_parse_and_differ() {
        let a = super::new_id();
        assert!(super::is_id(&a));
        assert_ne!(a, super::new_id());
        assert!(!super::is_id("not-an-id"));
    }
}
