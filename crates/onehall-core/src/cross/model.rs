use crate::error::HallError;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Wait in the queue; never interrupts a running turn.
    Queue,
    /// Merge into the turn that is running now; queues if none is.
    Steer,
}
impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }
}

/// A file that goes with a dispatch or a reply: what it is, not its bytes.
/// The bytes follow in chunks the receiver asks for (see `xfer`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileMeta {
    pub xfer_id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// A file on this host (or on its way here: `xfer_id` names the transfer).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileRef {
    pub name: String,
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub xfer_id: String,
}
impl FileRef {
    pub fn meta(&self) -> FileMeta {
        FileMeta { xfer_id: self.xfer_id.clone(), name: self.name.clone(), size: self.size, sha256: self.sha256.clone() }
    }
}

/// One cross-hall dispatch as it travels.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub request_id: String,
    /// Stamped by the relay from the authenticated link; never trusted as sent.
    pub origin_hall: String,
    /// Stamped by the relay with the sender's hall id; grants are keyed by it.
    #[serde(default)]
    pub origin_hall_id: String,
    pub origin_member: String,
    /// A hall name or id. Empty: the receiving hall.
    #[serde(default)]
    pub target_hall: String,
    /// A member name or id at the target; empty: the hall head.
    #[serde(default)]
    pub target_member: String,
    /// Hops this dispatch has made, this one included.
    pub hops: i64,
    pub mode: Mode,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub files: Vec<FileMeta>,
}

pub const TERMINAL: [&str; 7] = [
    "done",
    "failed",
    "cancelled",
    "stopped_by_sender",
    "interrupted",
    "timed_out",
    "steered",
];
pub fn is_terminal(status: &str) -> bool {
    TERMINAL.contains(&status) || status == "denied"
}

pub fn invalid(message: &str) -> HallError {
    HallError::invalid_input(message.to_owned())
}
pub fn conflict() -> HallError {
    HallError::new(
        crate::error::ErrorCode::AlreadyExists,
        "The item changed; reload and try again",
    )
}

pub const MAX_TITLE: usize = 160;
pub const MAX_BODY: usize = 6000;

/// Identifiers cross the wire: ASCII only, bounded.
pub fn identifier_valid(raw: &str) -> bool {
    crate::branches::pull::identifier_valid(raw)
}

pub fn envelope_valid(e: &Envelope) -> Result<(), HallError> {
    if !identifier_valid(&e.request_id) {
        return Err(invalid("The request id must be 1-100 of letters, digits and _.:-"));
    }
    let title = e.title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE || title.chars().any(char::is_control) {
        return Err(invalid("The title must be 1-160 characters on one line"));
    }
    if e.body.trim().is_empty()
        || e.body.chars().count() > MAX_BODY
        || e.body.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(invalid("The body must be 1-6000 characters"));
    }
    if e.origin_member.trim().is_empty() || e.origin_member.chars().count() > 80 {
        return Err(invalid("The origin member is required"));
    }
    Ok(())
}
