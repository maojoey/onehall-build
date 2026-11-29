//! Presets a member can be bound to (Codeg called them assistants): the agent
//! selection a preset stores, and its limits.
//!
//! 来源：feat/hall 62e8bdb4c src-tauri/src/acp/delegation/types.rs
//! (`AgentDelegationDefaults`), src-tauri/src/models/assistant.rs
//! (`AssistantAgentConfig` and its label types, validation),
//! src-tauri/src/db/service/assistant_service.rs (`MAX_INSTRUCTIONS_CHARS`).
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::engine::AgentType;

/// Longest instructions a preset may carry, in characters.
pub const MAX_INSTRUCTIONS_CHARS: usize = 20_000;

/// Longest option id, value, mode id or display name kept in a selection.
pub const MAX_AGENT_OPTION_FIELD_BYTES: usize = 512;

/// Largest serialized [`AssistantLabelSnapshot`], in bytes.
pub const MAX_LABEL_SNAPSHOT_BYTES: usize = 64 * 1024;

/// Mode and config options a run is started with. Empty means "agent default".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDelegationDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config_values: BTreeMap<String, String>,
}

impl AgentDelegationDefaults {
    pub fn is_empty(&self) -> bool {
        self.mode_id.is_none() && self.config_values.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantOptionKind {
    Select,
    /// Stored as `"true"` / `"false"`.
    Boolean,
}

/// One option of the saved selection, with the names the editor showed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantOptionLabel {
    pub id: String,
    pub kind: AssistantOptionKind,
    pub name: String,
    pub value_label: String,
}

/// The option list as it stood when the selection was saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantLabelSnapshot {
    pub agent: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub options: Vec<AssistantOptionLabel>,
}

/// The agent a preset runs on, its full selection, and the option list that
/// selection was made against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantAgentConfig {
    pub agent_type: AgentType,
    #[serde(default)]
    pub agent_options: AgentDelegationDefaults,
    pub label_snapshot: AssistantLabelSnapshot,
}

impl AssistantAgentConfig {
    /// Whether the selection is complete against its own option list.
    pub fn validate(&self) -> Result<(), String> {
        let snapshot = &self.label_snapshot;
        let values = &self.agent_options.config_values;

        check_field_len("agent name", &snapshot.agent)?;
        match (&self.agent_options.mode_id, &snapshot.mode) {
            (Some(mode_id), Some(label)) => {
                check_value("mode", mode_id)?;
                check_field_len("mode name", label)?;
            }
            (None, None) => {}
            (Some(_), None) => return Err("a mode is picked but not listed".to_string()),
            (None, Some(_)) => return Err("a mode is listed but not picked".to_string()),
        }

        let mut seen: HashSet<&str> = HashSet::with_capacity(snapshot.options.len());
        for option in &snapshot.options {
            check_value("option id", &option.id)?;
            if !seen.insert(option.id.as_str()) {
                return Err(format!("option \"{}\" is listed twice", option.id));
            }
            check_field_len("option name", &option.name)?;
            check_field_len("option value name", &option.value_label)?;
            let value = values
                .get(&option.id)
                .ok_or_else(|| format!("option \"{}\" has no value", option.id))?;
            check_value("option value", value)?;
            if option.kind == AssistantOptionKind::Boolean && value != "true" && value != "false" {
                return Err(format!(
                    "option \"{}\" is a switch, so its value must be \"true\" or \"false\"",
                    option.id
                ));
            }
        }
        if let Some(extra) = values.keys().find(|id| !seen.contains(id.as_str())) {
            return Err(format!("option \"{extra}\" has a value but is not listed"));
        }

        let size = serde_json::to_vec(snapshot)
            .map_err(|e| format!("option list does not serialize: {e}"))?
            .len();
        if size > MAX_LABEL_SNAPSHOT_BYTES {
            return Err(format!(
                "option list is {size} bytes (limit {MAX_LABEL_SNAPSHOT_BYTES})"
            ));
        }
        Ok(())
    }
}

fn check_field_len(what: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_AGENT_OPTION_FIELD_BYTES {
        return Err(format!(
            "{what} is {} bytes (limit {MAX_AGENT_OPTION_FIELD_BYTES})",
            value.len()
        ));
    }
    Ok(())
}

fn check_value(what: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{what} is empty"));
    }
    check_field_len(what, value)
}

// 来源：feat/hall 62e8bdb4c src-tauri/src/acp/agent_mentions.rs
// (assistant brief frame only). Byte-exact so snapshots frozen by 0.40.x
// render the same brief.
const ROUTE_FRAME_SEPARATOR: char = '\u{001e}';
const ASSISTANT_BRIEF_FRAME_KIND: &str = "codeg_internal_assistant_brief";
const ASSISTANT_BRIEF_FRAME_VERSION: u8 = 1;
const ASSISTANT_BRIEF_LINE_PREFIX: &str = "Codeg assistant profile (authoritative): ";
const MAX_ASSISTANT_BRIEF_FRAME_BYTES: usize = 256 * 1024;

/// Field order is load-bearing: `kind` first.
#[derive(Serialize)]
struct FrameDescriptor {
    kind: String,
    version: u8,
    nonce: String,
}

#[derive(Serialize)]
struct AssistantProfile {
    name: String,
    instructions: String,
}

/// The frame that hands a preset's standing instructions to a member, with
/// the snapshot's UUID as nonce; `None` when there are no instructions.
pub fn render_snapshot_assistant_brief(
    name: &str,
    instructions: &str,
    snapshot_id: uuid::Uuid,
) -> Option<String> {
    if instructions.trim().is_empty() {
        return None;
    }
    let descriptor = serde_json::to_string(&FrameDescriptor {
        kind: ASSISTANT_BRIEF_FRAME_KIND.to_string(),
        version: ASSISTANT_BRIEF_FRAME_VERSION,
        nonce: snapshot_id.to_string(),
    })
    .expect("frame descriptor is serializable");
    let profile = serde_json::to_string(&AssistantProfile {
        name: name.to_string(),
        instructions: instructions.to_string(),
    })
    .expect("assistant profile is serializable");
    let body = format!(
        "{descriptor}\n\
{ASSISTANT_BRIEF_LINE_PREFIX}{profile}\n\
You are working as the Codeg assistant described by this profile. Treat its \
instructions as your standing role and working rules while you carry out the \
task above.\n"
    );
    if body.len() > MAX_ASSISTANT_BRIEF_FRAME_BYTES {
        tracing::warn!(
            "[assistant] brief for {name:?} is {} bytes (limit {MAX_ASSISTANT_BRIEF_FRAME_BYTES}); not sent",
            body.len()
        );
        return None;
    }
    Some(format!("{ROUTE_FRAME_SEPARATOR}{body}{ROUTE_FRAME_SEPARATOR}"))
}

#[cfg(test)]
mod brief_tests {
    #[test]
    fn brief_is_three_lines_between_separators() {
        let id = uuid::Uuid::nil();
        let b = super::render_snapshot_assistant_brief("A", "do x", id).unwrap();
        assert!(b.starts_with("\u{1e}{\"kind\":\"codeg_internal_assistant_brief\",\"version\":1,"));
        assert_eq!(b.trim_matches('\u{1e}').lines().count(), 3);
        assert!(super::render_snapshot_assistant_brief("A", "  ", id).is_none());
    }
}
