//! How a run answers the agent's permission requests and questions.
//!
//! 来源：feat/hall 62e8bdb4c src-tauri/src/cli_run/policy.rs (`PermissionPolicy`,
//! values and serde names only). The names are stored in execution
//! snapshots, so they must not change. Enforcement is onehall-exec's (P3).
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicy {
    /// Refuse every request, once.
    Deny,
    /// Allow `read` / `search` requests; refuse the rest. Kept only so stored
    /// 0.40.x snapshots still parse: no tier produces it any more.
    Reads,
    /// Allow every request, once.
    Allow,
    /// Refuse, then end the run as "needs the owner".
    Fail,
    /// Answer nothing; a person answers the card. Never used for dispatched
    /// work (决定记录 3: dispatched work must not wait on a card).
    Wait,
}

impl PermissionPolicy {
    pub const ALL: [Self; 5] = [Self::Deny, Self::Reads, Self::Allow, Self::Fail, Self::Wait];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Reads => "reads",
            Self::Allow => "allow",
            Self::Fail => "fail",
            Self::Wait => "wait",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == value)
    }
}

#[cfg(test)]
mod tests {
    use super::PermissionPolicy;

    #[test]
    fn names_round_trip() {
        for p in PermissionPolicy::ALL {
            assert_eq!(PermissionPolicy::parse(p.as_str()), Some(p));
            assert_eq!(serde_json::to_value(p).unwrap(), p.as_str());
        }
    }
}
