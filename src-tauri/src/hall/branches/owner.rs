//! Read-only borrowing of the owner's own conversations.
//!
//! A sender whose rule allows it may list and read the conversations that ran
//! in the workspaces the rule opens. Nothing here writes: no row, no session
//! file, no connection. The rule is looked at on every call, so turning it off
//! closes the door at once.
use crate::{
    app_error::AppCommandError,
    db::service::agent_setting_service,
    models::{AgentType, ContentBlock, TurnRole},
    parsers::build_agent_parser,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde_json::{json, Value};

pub const PREFIX: &str = "owner:";
/// Most characters of one message handed out, so a long tool dump or pasted
/// file cannot flood the sender.
const MAX_TURN_CHARS: usize = 8_000;

fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Branch storage is unavailable")
}

fn sql(query: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}

pub fn is_owner_id(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// What a sender may do with an owner session id, said once.
pub fn read_only() -> AppCommandError {
    AppCommandError::invalid_input("The owner's own sessions can only be read")
}

fn conversation_of(id: &str) -> Result<i32, AppCommandError> {
    id.strip_prefix(PREFIX)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| AppCommandError::not_found("Session not found"))
}

/// A conversation is visible when the sender's rule is on, lets it read owner
/// sessions, and names an enabled workspace whose directory is the
/// conversation's folder.
const VISIBLE: &str = "c.deleted_at IS NULL AND f.deleted_at IS NULL AND c.kind='regular' \
     AND EXISTS(SELECT 1 FROM hall_branch_grant g \
       JOIN hall_branch_grant_workspace w ON w.grant_id=g.grant_id \
       JOIN hall_member m ON m.member_id=w.member_id AND m.enabled=1 \
       WHERE g.issuer_id=? AND g.enabled=1 AND g.read_owner_sessions=1 AND m.cwd=f.path)";

pub async fn list(
    db: &DatabaseConnection,
    issuer: &str,
    limit: i64,
    offset: i64,
) -> Result<Value, AppCommandError> {
    let rows = db
        .query_all(sql(
            &format!(
                "SELECT c.id,c.title,c.agent_type,c.status,c.updated_at,f.path FROM conversation c \
                 JOIN folder f ON f.id=c.folder_id WHERE {VISIBLE} \
                 ORDER BY c.updated_at DESC,c.id DESC LIMIT ? OFFSET ?"
            ),
            vec![issuer.into(), (limit + 1).into(), offset.into()],
        ))
        .await
        .map_err(storage)?;
    let mut sessions = Vec::new();
    for r in rows.iter().take(limit as usize) {
        let id: i32 = r.try_get("", "id").map_err(storage)?;
        sessions.push(json!({
            "sessionId": format!("{PREFIX}{id}"),
            "title": r.try_get::<Option<String>>("", "title").map_err(storage)?
                .unwrap_or_default(),
            "agent": r.try_get::<String>("", "agent_type").map_err(storage)?,
            "status": r.try_get::<String>("", "status").map_err(storage)?,
            "updatedAt": r.try_get::<String>("", "updated_at").map_err(storage)?,
            "readOnly": true,
        }));
    }
    let next = (rows.len() as i64 > limit).then(|| (offset + limit).to_string());
    Ok(json!({ "sessions": sessions, "nextCursor": next }))
}

fn clipped(text: String) -> String {
    if text.chars().count() <= MAX_TURN_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(MAX_TURN_CHARS).collect();
    cut.push('…');
    cut
}

pub async fn read(
    db: &DatabaseConnection,
    issuer: &str,
    session_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Value, AppCommandError> {
    let id = conversation_of(session_id)?;
    // The same question every time: an id outside the rule is "not found",
    // never "forbidden", so it says nothing about what exists.
    let row = db
        .query_one(sql(
            &format!(
                "SELECT c.title,c.agent_type,c.status,c.updated_at,c.external_id FROM conversation c \
                 JOIN folder f ON f.id=c.folder_id WHERE c.id=? AND {VISIBLE}"
            ),
            vec![id.into(), issuer.into()],
        ))
        .await
        .map_err(storage)?
        .ok_or_else(|| AppCommandError::not_found("Session not found"))?;
    let agent_raw: String = row.try_get("", "agent_type").map_err(storage)?;
    let external: Option<String> = row.try_get("", "external_id").map_err(storage)?;
    let mut turns = Vec::new();
    if let Some(external) = external {
        let agent: AgentType =
            serde_json::from_value(Value::String(agent_raw.clone())).map_err(storage)?;
        let env = agent_setting_service::load_agent_env(db, agent).await;
        let parsed = tokio::task::spawn_blocking(move || {
            build_agent_parser(agent, &env).get_conversation(&external)
        })
        .await
        .map_err(storage)?;
        // A transcript that is gone reads as an empty session.
        if let Ok(detail) = parsed {
            for t in detail.turns {
                let role = match t.role {
                    TurnRole::User => "user",
                    TurnRole::Assistant => "assistant",
                    TurnRole::System => continue,
                };
                // Words only: tool calls and their output stay with the owner.
                let text = t
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.trim().is_empty() {
                    continue;
                }
                turns.push(json!({
                    "role": role,
                    "text": clipped(text),
                    "at": t.timestamp.to_rfc3339(),
                }));
            }
        }
    }
    let total = turns.len() as i64;
    let page: Vec<Value> = turns
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    let next = (offset + limit < total).then(|| (offset + limit).to_string());
    Ok(json!({
        "sessionId": session_id,
        "title": row.try_get::<Option<String>>("", "title").map_err(storage)?.unwrap_or_default(),
        "agent": agent_raw,
        "status": row.try_get::<String>("", "status").map_err(storage)?,
        "updatedAt": row.try_get::<String>("", "updated_at").map_err(storage)?,
        "readOnly": true,
        "turns": page,
        "nextCursor": next,
    }))
}
