//! Lets an ordinary session hand work to a registered branch: start a session
//! there, talk to it, read it, stop it. Everything goes through the branch's
//! pull queue, so the branch's own intake rule decides what actually runs;
//! these tools grant nothing on the other computer.
//!
//! Two switches on this computer, both off until its owner turns them on: one
//! for the whole machine, and one per conversation. They are read on every
//! call, so turning one off stops a session that is already running.
use crate::{
    app_error::AppCommandError,
    hall::branches::pull::{self, ItemView, Operation},
};
use chrono::{SecondsFormat, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub(crate) mod migration;

const TOOLS: [&str; 7] = [
    "peer_list_branches",
    "peer_start_session",
    "peer_send_message",
    "peer_read_session",
    "peer_list_sessions",
    "peer_stop_session",
    "peer_request_status",
];
/// How long a tool waits for the branch before it hands back a request id to
/// ask about later.
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(400);

pub fn peer_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

/// The database the host-wide switch is read from at injection time, where
/// only a handle without state is at hand. Set once by [`PeerService::new`].
static GATE: std::sync::OnceLock<DatabaseConnection> = std::sync::OnceLock::new();

/// Whether this computer's owner has turned dispatching on at all.
pub async fn enabled() -> bool {
    match GATE.get() {
        Some(db) => switch(db).await.unwrap_or(false),
        None => false,
    }
}

fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Dispatch settings are unavailable")
}
fn sql(query: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn switch(db: &DatabaseConnection) -> Result<bool, AppCommandError> {
    Ok(db
        .query_one(sql("SELECT enabled FROM hall_peer_setting WHERE id=1", vec![]))
        .await
        .map_err(storage)?
        .map(|r| r.try_get::<i64>("", "enabled"))
        .transpose()
        .map_err(storage)?
        .is_some_and(|v| v == 1))
}

pub async fn set_enabled(db: &DatabaseConnection, on: bool) -> Result<Value, AppCommandError> {
    db.execute(sql(
        "UPDATE hall_peer_setting SET enabled=?,updated_at=? WHERE id=1",
        vec![i64::from(on).into(), now().into()],
    ))
    .await
    .map_err(storage)?;
    status(db).await
}

pub async fn allow_session(
    db: &DatabaseConnection,
    conversation_id: i32,
    allowed: bool,
) -> Result<Value, AppCommandError> {
    let statement = if allowed {
        sql(
            "INSERT INTO hall_peer_session(conversation_id,created_at) VALUES(?,?) \
             ON CONFLICT(conversation_id) DO NOTHING",
            vec![conversation_id.into(), now().into()],
        )
    } else {
        sql(
            "DELETE FROM hall_peer_session WHERE conversation_id=?",
            vec![conversation_id.into()],
        )
    };
    db.execute(statement).await.map_err(storage)?;
    status(db).await
}

pub async fn status(db: &DatabaseConnection) -> Result<Value, AppCommandError> {
    let sessions = db
        .query_all(sql(
            "SELECT conversation_id FROM hall_peer_session ORDER BY conversation_id",
            vec![],
        ))
        .await
        .map_err(storage)?
        .iter()
        .map(|r| r.try_get::<i64>("", "conversation_id").map_err(storage))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "enabled": switch(db).await?, "sessions": sessions }))
}

async fn session_allowed(db: &DatabaseConnection, conversation_id: i32) -> Result<bool, AppCommandError> {
    Ok(db
        .query_one(sql(
            "SELECT 1 FROM hall_peer_session WHERE conversation_id=?",
            vec![conversation_id.into()],
        ))
        .await
        .map_err(storage)?
        .is_some())
}

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields)]
pub enum PeerRequest {
    #[serde(rename = "peer_list_branches")]
    ListBranches {},
    #[serde(rename = "peer_start_session", rename_all = "camelCase")]
    StartSession {
        branch: String,
        workspace: String,
        text: String,
        client_id: String,
        title: Option<String>,
    },
    #[serde(rename = "peer_send_message", rename_all = "camelCase")]
    SendMessage {
        branch: String,
        session_id: String,
        text: String,
        client_id: String,
    },
    #[serde(rename = "peer_read_session", rename_all = "camelCase")]
    ReadSession {
        branch: String,
        session_id: String,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    #[serde(rename = "peer_list_sessions", rename_all = "camelCase")]
    ListSessions {
        branch: String,
        limit: Option<u32>,
        cursor: Option<String>,
        #[serde(default)]
        include_owner: bool,
    },
    #[serde(rename = "peer_stop_session", rename_all = "camelCase")]
    StopSession {
        branch: String,
        session_id: String,
        client_id: String,
    },
    #[serde(rename = "peer_request_status", rename_all = "camelCase")]
    RequestStatus { request_id: String },
}

/// The model's call, checked before it is sent on.
pub fn input(name: &str, args: Value) -> Result<Value, &'static str> {
    if !peer_tool(name) {
        return Err("Unknown tool");
    }
    let Value::Object(mut fields) = args else {
        return Err("Tool arguments must be an object");
    };
    if fields.contains_key("action") {
        return Err("The tool action is chosen by the host");
    }
    fields.insert("action".into(), Value::String(name.into()));
    let input = Value::Object(fields);
    serde_json::from_value::<PeerRequest>(input.clone()).map_err(|_| "Invalid tool arguments")?;
    Ok(input)
}

pub fn schemas() -> Vec<Value> {
    let branch = json!({"type":"string","minLength":1,"maxLength":128,
        "description":"A branch's name or id, as peer_list_branches shows it."});
    let session = json!({"type":"string","pattern":"^[A-Za-z0-9_.:-]{1,100}$",
        "description":"The sessionId peer_start_session returned."});
    let client = json!({"type":"string","pattern":"^[A-Za-z0-9_.:-]{1,80}$",
        "description":"Your own key for this request. Send the SAME key to retry it; a new key is a new request."});
    let limit = json!({"type":"integer","minimum":1,"maximum":100});
    let cursor = json!({"type":"string","maxLength":64});
    let tool = |name: &str, description: &str, props: Value, required: Value| {
        json!({"name": name, "description": description, "inputSchema": {
            "type":"object","properties":props,"required":required,"additionalProperties":false}})
    };
    vec![
        tool(
            "peer_list_branches",
            "List the branches you can send work to, and whether each is online now. \
             Call peer_list_sessions on a branch to learn the workspace names it opens to you.",
            json!({}),
            json!([]),
        ),
        tool(
            "peer_start_session",
            "Start a new session on a branch. The answer means the branch ACCEPTED the request, \
             not that the work is done: use peer_read_session to follow it. The branch's own \
             rules decide whether it runs; a refusal comes back with a reason. If the branch is \
             offline the request waits there, and you get a requestId to ask about with \
             peer_request_status. Never repeat a request with a new clientId.",
            json!({"branch":branch,"workspace":{"type":"string","minLength":1,"maxLength":100,
                "description":"A workspace name the branch opens to you."},
                "text":{"type":"string","minLength":1,"maxLength":8000},
                "clientId":client,"title":{"type":"string","maxLength":160}}),
            json!(["branch","workspace","text","clientId"]),
        ),
        tool(
            "peer_send_message",
            "Say something more in a session, once its previous message has finished. \
             It continues the same conversation.",
            json!({"branch":branch,"sessionId":session,
                "text":{"type":"string","minLength":1,"maxLength":16000},"clientId":client}),
            json!(["branch","sessionId","text","clientId"]),
        ),
        tool(
            "peer_read_session",
            "Read a session's state (status; while it waits, waitingFor says for what), its \
             latest result, and why the branch refused it, if it did. \
             A sessionId that starts with owner: is one of the branch owner's own sessions: it \
             returns the conversation text, read-only, and only if the branch allows it.",
            json!({"branch":branch,"sessionId":session,"limit":limit,"cursor":cursor}),
            json!(["branch","sessionId"]),
        ),
        tool(
            "peer_list_sessions",
            "List the sessions you started on a branch, and the workspaces it opens to you. \
             With includeOwner, list the branch owner's own sessions in those workspaces \
             instead, if the branch allows you to read them; they cannot be written to.",
            json!({"branch":branch,"limit":limit,"cursor":cursor,
                "includeOwner":{"type":"boolean"}}),
            json!(["branch"]),
        ),
        tool(
            "peer_stop_session",
            "Ask a branch to stop a session. Work already done is not undone.",
            json!({"branch":branch,"sessionId":session,"clientId":client}),
            json!(["branch","sessionId","clientId"]),
        ),
        tool(
            "peer_request_status",
            "Look up an earlier request by its requestId, after a timeout or an unclear result. \
             Do not repeat the request with a new clientId.",
            json!({"requestId":{"type":"string","minLength":1,"maxLength":64}}),
            json!(["requestId"]),
        ),
    ]
}

pub struct PeerService {
    db: DatabaseConnection,
    wait: Duration,
}

impl PeerService {
    pub fn new(db: DatabaseConnection) -> Self {
        let _ = GATE.set(db.clone());
        Self { db, wait: WAIT }
    }

    #[cfg(test)]
    pub(crate) fn with_wait(db: DatabaseConnection, wait: Duration) -> Self {
        Self { db, wait }
    }

    /// One call from the session whose conversation is `conversation`.
    pub async fn call(
        &self,
        conversation: Option<i32>,
        request: PeerRequest,
    ) -> Result<Value, AppCommandError> {
        let off = || {
            AppCommandError::invalid_input(
                "Dispatching to other computers is switched off for this session. \
                 Its owner can turn it on.",
            )
        };
        let conversation = conversation.ok_or_else(off)?;
        if !switch(&self.db).await? || !session_allowed(&self.db, conversation).await? {
            return Err(off());
        }
        let key = |raw: &str| -> Result<String, AppCommandError> {
            if !pull::identifier_valid(raw) || raw.len() > 80 {
                return Err(AppCommandError::invalid_input(
                    "clientId must be 1 to 80 characters of letters, digits, _ . : -",
                ));
            }
            // Keys only ever collide inside one conversation.
            Ok(format!("c{conversation}-{raw}"))
        };
        match request {
            PeerRequest::ListBranches {} => self.list_branches().await,
            PeerRequest::StartSession {
                branch,
                workspace,
                text,
                client_id,
                title,
            } => {
                let (id, _) = self.branch(&branch).await?;
                self.send(
                    &id,
                    &key(&client_id)?,
                    Operation::StartSession(pull::StartSession {
                        workspace,
                        text,
                        title,
                        fork_from: None,
                    }),
                )
                .await
            }
            PeerRequest::SendMessage {
                branch,
                session_id,
                text,
                client_id,
            } => {
                let (id, _) = self.branch(&branch).await?;
                self.send(
                    &id,
                    &key(&client_id)?,
                    Operation::SendMessage(pull::SendMessage { session_id, text }),
                )
                .await
            }
            PeerRequest::ReadSession {
                branch,
                session_id,
                limit,
                cursor,
            } => {
                let (id, _) = self.branch(&branch).await?;
                let client = format!("c{conversation}-read-{}", uuid::Uuid::new_v4().simple());
                self.send(
                    &id,
                    &client,
                    Operation::ReadSession(pull::ReadSession {
                        session_id,
                        limit,
                        cursor,
                    }),
                )
                .await
            }
            PeerRequest::ListSessions {
                branch,
                limit,
                cursor,
                include_owner,
            } => {
                let (id, _) = self.branch(&branch).await?;
                let client = format!("c{conversation}-list-{}", uuid::Uuid::new_v4().simple());
                self.send(
                    &id,
                    &client,
                    Operation::ListSessions(pull::ListSessions {
                        limit,
                        cursor,
                        include_owner,
                    }),
                )
                .await
            }
            PeerRequest::StopSession {
                branch,
                session_id,
                client_id,
            } => {
                let (id, _) = self.branch(&branch).await?;
                self.send(
                    &id,
                    &key(&client_id)?,
                    Operation::StopSession(pull::StopSession { session_id }),
                )
                .await
            }
            PeerRequest::RequestStatus { request_id } => {
                // Only this conversation's own requests are visible to it.
                let row = self
                    .db
                    .query_one(sql(
                        "SELECT branch_id FROM hall_pull_item WHERE item_id=? AND client_id LIKE ?",
                        vec![request_id.clone().into(), format!("c{conversation}-%").into()],
                    ))
                    .await
                    .map_err(storage)?
                    .ok_or_else(|| AppCommandError::invalid_input("Unknown requestId"))?;
                let branch: String = row.try_get("", "branch_id").map_err(storage)?;
                let item = pull::item(&self.db, &branch, &request_id).await?;
                self.settle(&branch, item).await
            }
        }
    }

    async fn branch(&self, key: &str) -> Result<(String, String), AppCommandError> {
        let rows = self
            .db
            .query_all(sql(
                "SELECT id,name FROM hall_branch WHERE enabled=1 AND (id=? OR lower(name)=lower(?))",
                vec![key.into(), key.into()],
            ))
            .await
            .map_err(storage)?;
        let mut found = Vec::new();
        for r in &rows {
            found.push((
                r.try_get::<String>("", "id").map_err(storage)?,
                r.try_get::<String>("", "name").map_err(storage)?,
            ));
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(AppCommandError::invalid_input(
                "No such branch. peer_list_branches shows the ones you can use.",
            )),
            _ => Err(AppCommandError::invalid_input(
                "Several branches have that name; use the branch id.",
            )),
        }
    }

    async fn list_branches(&self) -> Result<Value, AppCommandError> {
        let rows = self
            .db
            .query_all(sql(
                "SELECT b.id AS id,b.name AS name,c.lease_expires_at AS lease \
                 FROM hall_branch b JOIN hall_pull_credential c ON c.branch_id=b.id \
                 WHERE b.enabled=1 ORDER BY b.name,b.id",
                vec![],
            ))
            .await
            .map_err(storage)?;
        let at = now();
        let mut branches = Vec::new();
        for r in &rows {
            let lease: Option<String> = r.try_get("", "lease").map_err(storage)?;
            branches.push(json!({
                "id": r.try_get::<String>("", "id").map_err(storage)?,
                "name": r.try_get::<String>("", "name").map_err(storage)?,
                // The branch is asking for work right now.
                "online": lease.is_some_and(|l| l > at),
            }));
        }
        Ok(json!({ "branches": branches }))
    }

    async fn send(
        &self,
        branch: &str,
        client_id: &str,
        operation: Operation,
    ) -> Result<Value, AppCommandError> {
        let item = pull::enqueue(&self.db, branch, client_id, operation).await?;
        self.settle(branch, item).await
    }

    /// Waits a while for the branch; past that, hands back what to ask about.
    async fn settle(&self, branch: &str, mut item: ItemView) -> Result<Value, AppCommandError> {
        let deadline = Instant::now() + self.wait;
        loop {
            match item.status.as_str() {
                "done" => {
                    let mut value = item.result().unwrap_or(Value::Null);
                    if let Some(object) = value.as_object_mut() {
                        object.insert("requestId".into(), json!(item.item_id));
                    }
                    return Ok(value);
                }
                "failed" => {
                    let message = item
                        .result()
                        .and_then(|v| v["message"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| "The branch could not do that.".into());
                    return Err(AppCommandError::invalid_input(message));
                }
                "expired" => {
                    return Err(AppCommandError::invalid_input(
                        "The branch did not pick this up in time, so it was dropped and nothing \
                         was done. You may send it again with a new clientId.",
                    ))
                }
                "uncertain" => {
                    return Err(AppCommandError::invalid_input(
                        "The branch took this request and never answered, so it may or may not \
                         have run. Read the session to find out; do not send it again.",
                    ))
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Ok(json!({
                    "pending": true,
                    "requestId": item.item_id,
                    "status": item.status,
                    "hint": "The branch has not answered yet. Ask again with peer_request_status; \
                             do not repeat the request.",
                }));
            }
            tokio::time::sleep(POLL).await;
            item = pull::item(&self.db, branch, &item.item_id).await?;
        }
    }
}

#[cfg(test)]
mod tests;
