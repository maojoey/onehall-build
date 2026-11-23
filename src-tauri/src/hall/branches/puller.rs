//! Branch side of the pull queue. The branch asks headquarters for work over an
//! outbound connection, files each item as an inbox entry from the trusted
//! sender, and answers. Everything it takes is written down first, so a lost
//! answer is resent and an item is never run twice.
use super::{
    dispatch_result, grant, owner,
    inbox::{self, Envelope},
    pull::{self, Operation},
    service::{validate_endpoint, validate_uuid},
    trust::VerifiedIssuer,
};
use crate::app_error::AppCommandError;
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, FromQueryResult, Statement};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
use std::{sync::Arc, time::Duration};

/// How long one ask to headquarters may wait for work.
const WAIT_SECONDS: u64 = 25;
/// Items handled per visit before looking at the clock again.
const DRAIN_LIMIT: usize = 20;

fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Branch pull storage is unavailable")
}
fn sql(query: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveSource {
    pub issuer_id: String,
    pub base_url: String,
    pub branch_id: String,
    pub secret: String,
}

/// Public view; the credential never leaves the database.
#[derive(Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub issuer_id: String,
    pub base_url: String,
    pub branch_id: String,
    pub enabled: bool,
}

#[derive(FromQueryResult)]
pub struct Creds {
    pub issuer_id: String,
    pub base_url: String,
    pub branch_id: String,
    pub secret: String,
    pub receiver_id: String,
}

/// Remembers where to ask and as which trusted sender the work is filed. The
/// sender must already be trusted on this branch.
pub async fn save_source(
    db: &DatabaseConnection,
    input: SaveSource,
) -> Result<Source, AppCommandError> {
    let base_url = validate_endpoint(&input.base_url)?;
    validate_uuid(&input.branch_id)?;
    let issuer = uuid::Uuid::parse_str(&input.issuer_id)
        .map_err(|_| AppCommandError::invalid_input("Invalid sender identity"))?
        .to_string();
    if input.secret.len() != 43 {
        return Err(AppCommandError::invalid_input("Invalid pull credential"));
    }
    // The receiver id stays the same across edits so a restart keeps its lease.
    let changed = db
        .execute(sql(
            "INSERT INTO hall_pull_source \
             (issuer_id,base_url,branch_id,secret,receiver_id,enabled,created_at) \
             SELECT issuer_id,?,?,?,?,1,? FROM hall_branch_trust WHERE issuer_id=? AND enabled=1 \
             ON CONFLICT(issuer_id) DO UPDATE SET base_url=excluded.base_url,\
             branch_id=excluded.branch_id,secret=excluded.secret,enabled=1",
            vec![
                base_url.clone().into(),
                input.branch_id.clone().into(),
                input.secret.into(),
                format!("rcv-{}", uuid::Uuid::new_v4()).into(),
                now().into(),
                issuer.clone().into(),
            ],
        ))
        .await
        .map_err(storage)?;
    if changed.rows_affected() != 1 {
        return Err(AppCommandError::permission_denied(
            "The sender is not trusted on this computer",
        ));
    }
    Ok(Source {
        issuer_id: issuer,
        base_url,
        branch_id: input.branch_id,
        enabled: true,
    })
}

pub async fn list_sources(db: &DatabaseConnection) -> Result<Vec<Source>, AppCommandError> {
    Source::find_by_statement(sql(
        "SELECT issuer_id,base_url,branch_id,enabled FROM hall_pull_source ORDER BY created_at",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// An item as headquarters hands it over.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Taken {
    pub item_id: String,
    pub client_id: String,
    #[serde(flatten)]
    pub operation: Operation,
    pub delivery_token: String,
}

/// Headquarters as seen from a branch; the HTTP form is the only real one.
#[async_trait]
pub trait Hq: Send + Sync {
    async fn receive(&self, from: &Creds, wait_seconds: u64)
        -> Result<Option<Taken>, AppCommandError>;
    async fn reply(
        &self,
        from: &Creds,
        item_id: &str,
        delivery_token: &str,
        result: &Value,
        is_error: bool,
    ) -> Result<(), AppCommandError>;
}

pub struct HttpHq {
    client: reqwest::Client,
}
impl HttpHq {
    pub fn new() -> Result<Self, AppCommandError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(WAIT_SECONDS + 15))
            .gzip(false)
            .brotli(false)
            .build()
            .map_err(|_| AppCommandError::network("Pull client unavailable"))?;
        Ok(Self { client })
    }
    async fn post(
        &self,
        from: &Creds,
        path: &str,
        body: &Value,
    ) -> Result<reqwest::Response, AppCommandError> {
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!(
            "Bearer {}.{}",
            from.branch_id, from.secret
        ))
        .map_err(|_| AppCommandError::network("Invalid pull credential"))?;
        authorization.set_sensitive(true);
        let response = self
            .client
            .post(format!("{}/hall-dispatch/v3{path}", from.base_url))
            .header(reqwest::header::AUTHORIZATION, authorization)
            .json(body)
            .send()
            .await
            .map_err(|_| AppCommandError::network("Headquarters is unreachable"))?;
        if !response.status().is_success() {
            return Err(AppCommandError::network("Headquarters refused the request"));
        }
        Ok(response)
    }
}
#[async_trait]
impl Hq for HttpHq {
    async fn receive(
        &self,
        from: &Creds,
        wait_seconds: u64,
    ) -> Result<Option<Taken>, AppCommandError> {
        let body = json!({"receiverId": from.receiver_id, "waitSeconds": wait_seconds});
        let value: Value = self
            .post(from, "/receive", &body)
            .await?
            .json()
            .await
            .map_err(|_| AppCommandError::network("Unreadable answer from headquarters"))?;
        match value.get("item") {
            Some(Value::Null) | None => Ok(None),
            Some(item) => serde_json::from_value(item.clone())
                .map(Some)
                .map_err(|_| AppCommandError::network("Unreadable work from headquarters")),
        }
    }
    async fn reply(
        &self,
        from: &Creds,
        item_id: &str,
        delivery_token: &str,
        result: &Value,
        is_error: bool,
    ) -> Result<(), AppCommandError> {
        let body = json!({"itemId": item_id, "deliveryToken": delivery_token,
                          "result": result, "isError": is_error});
        self.post(from, "/reply", &body).await.map(|_| ())
    }
}

/// What the branch can do to a running session; the team controller does it.
#[async_trait]
pub trait SessionHost: Send + Sync {
    /// Asks a running task to stop. `false` when nothing was running.
    async fn cancel(&self, task_id: &str) -> Result<bool, AppCommandError>;
}

#[derive(FromQueryResult)]
struct TaskLink {
    task_id: Option<String>,
}

async fn task_of(
    db: &DatabaseConnection,
    issuer: &str,
    dispatch: &str,
) -> Result<Option<String>, AppCommandError> {
    Ok(TaskLink::find_by_statement(sql(
        "SELECT task_id FROM hall_branch_task_binding WHERE issuer_id=? AND dispatch_id=?",
        vec![issuer.into(), dispatch.into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .and_then(|l| l.task_id))
}

/// The session id a sender sees is the dispatch id, so it exists from the
/// moment the work is filed, before any task does.
fn dispatch_id(issuer: &str, client_id: &str) -> String {
    let digest = sha2::Sha256::digest(format!("onehall-pull:{issuer}:{client_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

fn first_line_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Session");
    let clean: String = line.chars().filter(|c| !c.is_control()).take(160).collect();
    if clean.trim().is_empty() {
        "Session".into()
    } else {
        clean
    }
}

fn error_text(e: &AppCommandError) -> Value {
    json!({ "message": e.message })
}

async fn start_session(
    db: &DatabaseConnection,
    issuer: &VerifiedIssuer,
    client_id: &str,
    a: &pull::StartSession,
) -> Result<Value, AppCommandError> {
    if a.fork_from.is_some() {
        return Err(AppCommandError::invalid_input(
            "Forking a session is not available yet",
        ));
    }
    let id = dispatch_id(issuer.id(), client_id);
    let member_ref = a.workspace.clone();
    let receipt = inbox::receive_verified(
        db,
        issuer,
        Envelope {
            dispatch_id: id.clone(),
            member_ref: member_ref.clone(),
            title: a
                .title
                .clone()
                .map(|t| t.trim().to_owned())
                .unwrap_or_else(|| first_line_title(&a.text)),
            description: a.text.clone(),
        },
    )
    .await?;
    let status = reported(db, issuer, &member_ref, receipt.status).await?;
    Ok(json!({ "sessionId": id, "status": status }))
}

/// The inbox files everything as awaiting confirmation; when the intake rule
/// will start it within moments, say so instead.
async fn reported(
    db: &DatabaseConnection,
    issuer: &VerifiedIssuer,
    member_ref: &str,
    status: String,
) -> Result<String, AppCommandError> {
    if status == "awaiting_confirmation"
        && grant::starts_on_its_own(db, issuer.id(), member_ref).await?
    {
        return Ok("starting".into());
    }
    Ok(status)
}

async fn read_session(
    db: &DatabaseConnection,
    issuer: &VerifiedIssuer,
    a: &pull::ReadSession,
) -> Result<Value, AppCommandError> {
    if owner::is_owner_id(&a.session_id) {
        let offset = cursor_of(a.cursor.as_deref())?;
        return owner::read(db, issuer.id(), &a.session_id, i64::from(a.limit.unwrap_or(20)), offset)
            .await;
    }
    // The newest message's work is the session's current state.
    let (turn, latest) = latest_turn(db, issuer.id(), &a.session_id).await?;
    let report = dispatch_result::detail(db, issuer, &latest).await?;
    let mut value = serde_json::to_value(&report).map_err(storage)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("sessionId".into(), json!(a.session_id));
        object.insert("turn".into(), json!(turn));
    }
    // Why the rule did or did not start it, when the rule looked at it.
    let intake = db
        .query_one(sql(
            "SELECT state,reason FROM hall_branch_grant_run WHERE issuer_id=? AND dispatch_id=?",
            vec![issuer.id().into(), latest.clone().into()],
        ))
        .await
        .map_err(storage)?
        .map(|r| {
            Ok::<_, AppCommandError>(json!({
                "state": r.try_get::<String>("", "state").map_err(storage)?,
                "reason": r.try_get::<String>("", "reason").map_err(storage)?,
            }))
        })
        .transpose()?;
    let looked_at = intake.is_some();
    if let (Some(object), Some(intake)) = (value.as_object_mut(), intake) {
        object.insert("intake".into(), intake);
    }
    // `status` is what the session is doing now; the request's own status
    // (accepted, say) stays as `requestStatus`.
    let request = report.item.receipt.status.as_str();
    let task = report.task.as_ref();
    let (status, waiting) = match (request, task) {
        ("rejected", _) => ("rejected".to_owned(), None),
        (_, Some(t)) if t.status == "queued" => (
            t.status.clone(),
            Some(waiting_for(db, &t.task_id).await?),
        ),
        (_, Some(t)) => (t.status.clone(), None),
        ("awaiting_confirmation", None) => {
            let member_ref = report.item.receipt.member_ref.clone();
            // Once the rule has looked and left it, only a person can start it.
            if !looked_at && grant::starts_on_its_own(db, issuer.id(), &member_ref).await? {
                ("starting".to_owned(), None)
            } else {
                (
                    "awaiting_confirmation".to_owned(),
                    Some("the branch owner to accept it"),
                )
            }
        }
        (_, None) => ("starting".to_owned(), None),
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("requestStatus".into(), json!(request));
        object.insert("status".into(), json!(status));
        if let Some(waiting) = waiting {
            object.insert("waitingFor".into(), json!(waiting));
        }
    }
    Ok(value)
}

/// What queued work waits for, in the sender's terms.
async fn waiting_for(db: &DatabaseConnection, task: &str) -> Result<&'static str, AppCommandError> {
    let row = db
        .query_one(sql(
            "SELECT EXISTS(SELECT 1 FROM hall_task_attempt b JOIN hall_task_dispatch d \
             ON d.attempt_id=b.attempt_id WHERE b.member_id=t.member_id \
             AND b.status='interrupted' AND d.review_required=1) AS review, \
             EXISTS(SELECT 1 FROM hall_task_attempt b WHERE b.member_id=t.member_id \
             AND b.task_id<>t.task_id AND b.status IN \
             ('starting','running','awaiting_permission','cancel_requested')) AS busy \
             FROM hall_task t WHERE t.task_id=?",
            vec![task.into()],
        ))
        .await
        .map_err(storage)?;
    let flag = |name: &str| -> Result<bool, AppCommandError> {
        Ok(match &row {
            Some(r) => r.try_get::<bool>("", name).map_err(storage)?,
            None => false,
        })
    };
    Ok(if flag("review")? {
        "the branch owner to review an earlier run in this workspace"
    } else if flag("busy")? {
        "another run in this workspace to finish"
    } else {
        "a free slot: the branch is running as much as it allows at once"
    })
}

fn cursor_of(cursor: Option<&str>) -> Result<i64, AppCommandError> {
    Ok(cursor
        .map(|c| {
            c.parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| AppCommandError::invalid_input("Invalid cursor"))
        })
        .transpose()?
        .unwrap_or(0))
}

/// A message's status and update time: its task's status once it has one,
/// so stopped work reads `cancelled` rather than the request's `accepted`.
const SESSION_STATE: &str = "CASE WHEN i.status<>'rejected' AND k.status IS NOT NULL \
     THEN k.status ELSE i.status END AS status,i.updated_at FROM hall_branch_inbox i \
     LEFT JOIN hall_branch_task_binding b ON b.issuer_id=i.issuer_id \
     AND b.dispatch_id=i.dispatch_id LEFT JOIN hall_task k ON k.task_id=b.task_id";

async fn list_sessions(
    db: &DatabaseConnection,
    issuer: &VerifiedIssuer,
    a: &pull::ListSessions,
) -> Result<Value, AppCommandError> {
    let limit = i64::from(a.limit.unwrap_or(20));
    let offset = cursor_of(a.cursor.as_deref())?;
    if a.include_owner {
        return owner::list(db, issuer.id(), limit, offset).await;
    }
    let rows = db
        .query_all(sql(
            &format!(
                "SELECT i.dispatch_id,i.title,{SESSION_STATE} WHERE i.issuer_id=? \
                 AND NOT EXISTS(SELECT 1 FROM hall_pull_turn t \
                 WHERE t.issuer_id=i.issuer_id AND t.dispatch_id=i.dispatch_id) \
                 ORDER BY i.created_at DESC,i.dispatch_id LIMIT ? OFFSET ?"
            ),
            vec![issuer.id().into(), (limit + 1).into(), offset.into()],
        ))
        .await
        .map_err(storage)?;
    let mut sessions = Vec::new();
    for r in rows.iter().take(limit as usize) {
        let session: String = r.try_get("", "dispatch_id").map_err(storage)?;
        let (turn, latest) = latest_turn(db, issuer.id(), &session).await?;
        // A session's state is its newest message's.
        let current = if turn == 0 {
            None
        } else {
            db.query_one(sql(
                &format!("SELECT {SESSION_STATE} WHERE i.issuer_id=? AND i.dispatch_id=?"),
                vec![issuer.id().into(), latest.into()],
            ))
            .await
            .map_err(storage)?
        };
        let from = current.as_ref().unwrap_or(r);
        sessions.push(json!({
            "sessionId": session,
            "title": r.try_get::<String>("", "title").map_err(storage)?,
            "status": from.try_get::<String>("", "status").map_err(storage)?,
            "updatedAt": from.try_get::<String>("", "updated_at").map_err(storage)?,
            "turns": turn + 1,
        }));
    }
    let next = (rows.len() as i64 > limit).then(|| (offset + limit).to_string());
    // The names the sender may ask for, so it need not guess them. Only
    // while the rule is on; none otherwise.
    let workspaces = db
        .query_all(sql(
            "SELECT w.name AS name FROM hall_branch_grant g \
             JOIN hall_branch_grant_workspace w ON w.grant_id=g.grant_id \
             WHERE g.issuer_id=? AND g.enabled=1 ORDER BY w.name",
            vec![issuer.id().into()],
        ))
        .await
        .map_err(storage)?
        .iter()
        .map(|r| r.try_get::<String>("", "name").map_err(storage))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "sessions": sessions, "nextCursor": next, "workspaces": workspaces }))
}

async fn stop_session(
    db: &DatabaseConnection,
    host: &dyn SessionHost,
    issuer: &VerifiedIssuer,
    a: &pull::StopSession,
) -> Result<Value, AppCommandError> {
    if owner::is_owner_id(&a.session_id) {
        return Err(owner::read_only());
    }
    inbox::get_verified(db, issuer, &a.session_id).await?;
    // The newest message is the one that can still be running.
    let (_, latest) = latest_turn(db, issuer.id(), &a.session_id).await?;
    let detail = inbox::get_verified(db, issuer, &latest).await?;
    // Work the rule has not started yet is simply withdrawn.
    let withdrawn = grant::stop_unstarted(db, issuer.id(), &latest).await?;
    let task = task_of(db, issuer.id(), &latest).await?;
    if task.is_none() && detail.receipt.status == "awaiting_confirmation" {
        inbox::decide(
            db,
            issuer.id(),
            &latest,
            detail.receipt.revision,
            inbox::Decision::Reject,
        )
        .await?;
        return Ok(json!({ "stopRequested": true, "droppedQueued": 0 }));
    }
    if withdrawn {
        // Its task, made but not started, ends too, so it reads as stopped.
        let dropped = match &task {
            Some(task) => drop_unstarted(db, task).await?,
            None => true,
        };
        if dropped {
            return Ok(json!({ "stopRequested": true, "droppedQueued": i32::from(task.is_some()) }));
        }
    }
    let stopped = match task {
        Some(task) => host.cancel(&task).await?,
        None => false,
    };
    Ok(json!({ "stopRequested": stopped, "droppedQueued": 0 }))
}

/// Cancels a task that has not started. False when it already has, so the
/// caller stops the run instead.
async fn drop_unstarted(db: &DatabaseConnection, task: &str) -> Result<bool, AppCommandError> {
    let t = crate::hall::tasks::get_task(db, task.to_owned()).await?.task;
    Ok(match t.status.as_str() {
        "draft" => crate::hall::tasks::cancel_task(db, task.to_owned(), t.revision)
            .await
            .is_ok(),
        "queued" => crate::hall::tasks::queue::QueueHost::new(db.clone(), 1)?
            .cancel_queued(task, t.revision)
            .await
            .is_ok(),
        _ => false,
    })
}

/// The newest message of a session that was actually filed: its number (the
/// first message is 0) and its dispatch id. A message whose number was taken
/// but never filed, because the branch stopped in between, does not count.
async fn latest_turn(
    db: &DatabaseConnection,
    issuer: &str,
    session: &str,
) -> Result<(i64, String), AppCommandError> {
    let row = db
        .query_one(sql(
            "SELECT t.turn_no AS turn_no,t.dispatch_id AS dispatch_id FROM hall_pull_turn t \
             JOIN hall_branch_inbox i ON i.issuer_id=t.issuer_id AND i.dispatch_id=t.dispatch_id \
             WHERE t.issuer_id=? AND t.session_id=? ORDER BY t.turn_no DESC LIMIT 1",
            vec![issuer.into(), session.into()],
        ))
        .await
        .map_err(storage)?;
    match row {
        Some(r) => Ok((
            r.try_get("", "turn_no").map_err(storage)?,
            r.try_get("", "dispatch_id").map_err(storage)?,
        )),
        None => Ok((0, session.to_owned())),
    }
}

/// Where a session stands after its newest message ended: the conversation
/// and agent session to go on in. Only once the work is over and its process
/// confirmed gone, so two runs never drive one session.
async fn continuation_point(
    db: &DatabaseConnection,
    issuer: &str,
    dispatch: &str,
) -> Result<(i32, String), AppCommandError> {
    let row = db
        .query_one(sql(
            "SELECT t.status AS status,rt.conversation_id AS conversation,\
             rt.external_session_id AS session,rt.exit_confirmed_at AS exited \
             FROM hall_branch_task_binding b JOIN hall_task t ON t.task_id=b.task_id \
             JOIN hall_task_attempt a ON a.task_id=t.task_id \
             LEFT JOIN hall_task_runtime rt ON rt.attempt_id=a.attempt_id \
             WHERE b.issuer_id=? AND b.dispatch_id=? ORDER BY a.attempt_number DESC LIMIT 1",
            vec![issuer.into(), dispatch.into()],
        ))
        .await
        .map_err(storage)?
        .ok_or_else(|| AppCommandError::invalid_input("The session has not started yet"))?;
    let status: String = row.try_get("", "status").map_err(storage)?;
    if !matches!(status.as_str(), "succeeded" | "failed" | "interrupted" | "cancelled") {
        return Err(AppCommandError::invalid_input(
            "The session is still working on the previous message",
        ));
    }
    let exited: Option<String> = row.try_get("", "exited").map_err(storage)?;
    let conversation: Option<i32> = row.try_get("", "conversation").map_err(storage)?;
    let session: Option<String> = row.try_get("", "session").map_err(storage)?;
    match (exited, conversation, session) {
        (Some(_), Some(c), Some(s)) => Ok((c, s)),
        (None, ..) => Err(AppCommandError::invalid_input(
            "The previous message has not been confirmed finished yet",
        )),
        _ => Err(AppCommandError::invalid_input(
            "The session has nothing to continue",
        )),
    }
}

/// A follow-up message is one more piece of work in the same session, filed
/// like any other: the intake rule, tier and refusals all apply again.
async fn send_message(
    db: &DatabaseConnection,
    issuer: &VerifiedIssuer,
    client_id: &str,
    a: &pull::SendMessage,
) -> Result<Value, AppCommandError> {
    if owner::is_owner_id(&a.session_id) {
        return Err(owner::read_only());
    }
    let first = db
        .query_one(sql(
            "SELECT member_ref,title FROM hall_branch_inbox WHERE issuer_id=? AND dispatch_id=?",
            vec![issuer.id().into(), a.session_id.clone().into()],
        ))
        .await
        .map_err(storage)?
        .ok_or_else(|| AppCommandError::not_found("Unknown session"))?;
    if db
        .query_one(sql(
            "SELECT 1 FROM hall_pull_turn WHERE issuer_id=? AND dispatch_id=?",
            vec![issuer.id().into(), a.session_id.clone().into()],
        ))
        .await
        .map_err(storage)?
        .is_some()
    {
        return Err(AppCommandError::invalid_input(
            "Send messages to the session id the first message returned",
        ));
    }
    let id = dispatch_id(issuer.id(), client_id);
    let filed = db
        .query_one(sql(
            "SELECT 1 FROM hall_pull_turn WHERE issuer_id=? AND dispatch_id=?",
            vec![issuer.id().into(), id.clone().into()],
        ))
        .await
        .map_err(storage)?
        .is_some();
    if !filed {
        let (last, previous) = latest_turn(db, issuer.id(), &a.session_id).await?;
        let (conversation, session) = continuation_point(db, issuer.id(), &previous).await?;
        // Numbered before filed: a crash in between leaves a number nobody
        // uses, which `latest_turn` skips.
        let max: i64 = db
            .query_one(sql(
                "SELECT COALESCE(MAX(turn_no),0) AS n FROM hall_pull_turn \
                 WHERE issuer_id=? AND session_id=?",
                vec![issuer.id().into(), a.session_id.clone().into()],
            ))
            .await
            .map_err(storage)?
            .map(|r| r.try_get("", "n"))
            .transpose()
            .map_err(storage)?
            .unwrap_or(last);
        db.execute(sql(
            "INSERT INTO hall_pull_turn(issuer_id,session_id,turn_no,dispatch_id,\
             resume_conversation,resume_session,created_at) VALUES(?,?,?,?,?,?,?)",
            vec![
                issuer.id().into(),
                a.session_id.clone().into(),
                (max + 1).into(),
                id.clone().into(),
                conversation.into(),
                session.into(),
                now().into(),
            ],
        ))
        .await
        .map_err(storage)?;
    }
    let member_ref: String = first.try_get("", "member_ref").map_err(storage)?;
    let receipt = inbox::receive_verified(
        db,
        issuer,
        Envelope {
            dispatch_id: id.clone(),
            member_ref: member_ref.clone(),
            title: first.try_get("", "title").map_err(storage)?,
            description: a.text.clone(),
        },
    )
    .await?;
    let status = reported(db, issuer, &member_ref, receipt.status).await?;
    Ok(json!({ "sessionId": a.session_id, "messageId": id, "status": status }))
}

/// Runs one operation as the trusted sender this source is bound to.
pub async fn execute(
    db: &DatabaseConnection,
    host: &dyn SessionHost,
    issuer_id: &str,
    client_id: &str,
    operation: &Operation,
) -> Result<Value, AppCommandError> {
    operation.validate()?;
    let issuer = VerifiedIssuer::for_pulled_work(db, issuer_id).await?;
    match operation {
        Operation::StartSession(a) => start_session(db, &issuer, client_id, a).await,
        Operation::ReadSession(a) => read_session(db, &issuer, a).await,
        Operation::ListSessions(a) => list_sessions(db, &issuer, a).await,
        Operation::StopSession(a) => stop_session(db, host, &issuer, a).await,
        Operation::SendMessage(a) => send_message(db, &issuer, client_id, a).await,
    }
}

#[derive(FromQueryResult)]
struct Unfinished {
    item_id: String,
    delivery_token: String,
    client_id: String,
    args: String,
    outcome: Option<String>,
}

fn outcome_parts(text: &str) -> (Value, bool) {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    (
        v.get("result").cloned().unwrap_or(Value::Null),
        v.get("isError").and_then(Value::as_bool).unwrap_or(true),
    )
}

async fn record_outcome(
    db: &DatabaseConnection,
    issuer: &str,
    item: &str,
    result: &Result<Value, AppCommandError>,
) -> Result<(), AppCommandError> {
    let outcome = match result {
        Ok(v) => json!({ "isError": false, "result": v }),
        Err(e) => json!({ "isError": true, "result": error_text(e) }),
    };
    db.execute(sql(
        "UPDATE hall_pull_taken SET outcome=?,updated_at=? \
         WHERE issuer_id=? AND item_id=? AND outcome IS NULL",
        vec![
            outcome.to_string().into(),
            now().into(),
            issuer.into(),
            item.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

async fn send_outcome(
    db: &DatabaseConnection,
    hq: &dyn Hq,
    from: &Creds,
    row: &Unfinished,
) -> Result<(), AppCommandError> {
    let Some(text) = &row.outcome else {
        return Ok(());
    };
    let (result, is_error) = outcome_parts(text);
    hq.reply(from, &row.item_id, &row.delivery_token, &result, is_error)
        .await?;
    db.execute(sql(
        "UPDATE hall_pull_taken SET replied=1,updated_at=? WHERE issuer_id=? AND item_id=?",
        vec![now().into(), from.issuer_id.clone().into(), row.item_id.clone().into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// After a restart: finish what was taken but not answered. Items that are safe
/// to repeat are run again; a follow-up message is never run a second time.
async fn recover(
    db: &DatabaseConnection,
    hq: &dyn Hq,
    host: &dyn SessionHost,
    from: &Creds,
) -> Result<(), AppCommandError> {
    let rows = Unfinished::find_by_statement(sql(
        "SELECT item_id,delivery_token,client_id,args,outcome FROM hall_pull_taken \
         WHERE issuer_id=? AND replied=0 ORDER BY created_at,item_id",
        vec![from.issuer_id.clone().into()],
    ))
    .all(db)
    .await
    .map_err(storage)?;
    for mut row in rows {
        if row.outcome.is_none() {
            let operation: Result<Operation, _> = serde_json::from_str(&row.args);
            let result = match operation {
                Ok(Operation::SendMessage(_)) | Err(_) => Err(AppCommandError::invalid_input(
                    "The branch restarted while handling this; check the session before resending",
                )),
                Ok(op) => execute(db, host, &from.issuer_id, &row.client_id, &op).await,
            };
            record_outcome(db, &from.issuer_id, &row.item_id, &result).await?;
            row.outcome = Some(
                match &result {
                    Ok(v) => json!({ "isError": false, "result": v }),
                    Err(e) => json!({ "isError": true, "result": error_text(e) }),
                }
                .to_string(),
            );
        }
        send_outcome(db, hq, from, &row).await?;
    }
    Ok(())
}

async fn handle(
    db: &DatabaseConnection,
    hq: &dyn Hq,
    host: &dyn SessionHost,
    from: &Creds,
    item: Taken,
) -> Result<(), AppCommandError> {
    let args = serde_json::to_string(&item.operation).map_err(storage)?;
    let stamp = now();
    // Written before anything is done, so a crash leaves a trace to recover.
    db.execute(sql(
        "INSERT INTO hall_pull_taken \
         (issuer_id,item_id,delivery_token,operation,client_id,args,created_at,updated_at) \
         VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(issuer_id,item_id) DO NOTHING",
        vec![
            from.issuer_id.clone().into(),
            item.item_id.clone().into(),
            item.delivery_token.clone().into(),
            item.operation.name().into(),
            item.client_id.clone().into(),
            args.into(),
            stamp.clone().into(),
            stamp.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    let already = db
        .query_one(sql(
            "SELECT outcome FROM hall_pull_taken WHERE issuer_id=? AND item_id=?",
            vec![from.issuer_id.clone().into(), item.item_id.clone().into()],
        ))
        .await
        .map_err(storage)?
        .and_then(|r| r.try_get::<Option<String>>("", "outcome").ok().flatten());
    if already.is_none() {
        let result = execute(db, host, &from.issuer_id, &item.client_id, &item.operation).await;
        record_outcome(db, &from.issuer_id, &item.item_id, &result).await?;
    }
    let row = Unfinished::find_by_statement(sql(
        "SELECT item_id,delivery_token,client_id,args,outcome FROM hall_pull_taken \
         WHERE issuer_id=? AND item_id=?",
        vec![from.issuer_id.clone().into(), item.item_id.clone().into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .ok_or_else(|| storage("missing"))?;
    send_outcome(db, hq, from, &row).await
}

async fn sources(db: &DatabaseConnection) -> Result<Vec<Creds>, AppCommandError> {
    Creds::find_by_statement(sql(
        "SELECT s.issuer_id,s.base_url,s.branch_id,s.secret,s.receiver_id FROM hall_pull_source s \
         JOIN hall_branch_trust t ON t.issuer_id=s.issuer_id AND t.enabled=1 \
         WHERE s.enabled=1 ORDER BY s.created_at",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// One visit to one headquarters. Returns how many items it handled.
pub async fn visit(
    db: &DatabaseConnection,
    hq: &dyn Hq,
    host: &dyn SessionHost,
    from: &Creds,
    wait_seconds: u64,
) -> Result<usize, AppCommandError> {
    recover(db, hq, host, from).await?;
    let mut handled = 0;
    while handled < DRAIN_LIMIT {
        let wait = if handled == 0 { wait_seconds } else { 0 };
        let Some(item) = hq.receive(from, wait).await? else {
            break;
        };
        handled += 1;
        handle(db, hq, host, from, item).await?;
    }
    Ok(handled)
}

/// Runs for the life of the app. Nothing here can start a task by itself: work
/// still goes through the intake rule for its sender.
pub fn spawn_worker(db: DatabaseConnection, host: Arc<dyn SessionHost>) {
    tokio::spawn(async move {
        let Ok(hq) = HttpHq::new() else {
            return;
        };
        loop {
            let list = sources(&db).await.unwrap_or_default();
            if list.is_empty() {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
            // A long ask only makes sense when there is one headquarters.
            let wait = if list.len() == 1 { WAIT_SECONDS } else { 0 };
            let mut failed = false;
            for from in &list {
                if visit(&db, &hq, host.as_ref(), from, wait).await.is_err() {
                    failed = true;
                }
            }
            let pause = if failed { 10 } else if wait == 0 { 3 } else { 1 };
            tokio::time::sleep(Duration::from_secs(pause)).await;
        }
    });
}

#[async_trait]
impl SessionHost for crate::hall::tasks::runtime::control::Controller {
    async fn cancel(&self, task_id: &str) -> Result<bool, AppCommandError> {
        let detail = crate::hall::tasks::get_task(self.database(), task_id.to_owned()).await?;
        match Self::cancel(self, task_id.to_owned(), detail.task.revision).await {
            Ok(_) => Ok(true),
            // Not running: nothing to stop.
            Err(_) => Ok(false),
        }
    }
}
