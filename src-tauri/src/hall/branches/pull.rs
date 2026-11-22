//! Headquarters-side queue that branches pull from. Headquarters only queues;
//! a branch asks for work over an outbound connection, so it never has to be
//! reachable. A claimed item is handed out once and is never resent: if the
//! branch does not answer it becomes `uncertain` and a person decides.
use crate::app_error::AppCommandError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, FromQueryResult, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type Tag = Hmac<Sha256>;
const DOMAIN: &[u8] = b"onehall-pull-credential-v1";
/// A receiver keeps the queue for this long after each ask.
pub const LEASE_SECONDS: i64 = 90;
/// Work nobody took within this time is dropped.
pub const QUEUED_EXPIRES_SECONDS: i64 = 3600;
/// Work taken but not answered within this time becomes `uncertain`.
pub const UNCERTAIN_AFTER_SECONDS: i64 = 900;
const MAX_TEXT_CHARS: usize = 16_000;
/// A new session's first message becomes an inbox description, which is shorter.
const MAX_START_CHARS: usize = 8_000;
const MAX_RESULT_BYTES: usize = 64 * 1024;
const MAX_QUEUED_PER_BRANCH: i64 = 200;

/// Identifiers cross the wire and name sessions: ASCII only, bounded.
pub fn identifier_valid(raw: &str) -> bool {
    (1..=100).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn text_valid(raw: &str) -> bool {
    !raw.trim().is_empty()
        && raw.chars().count() <= MAX_TEXT_CHARS
        && !raw
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "operation",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Operation {
    StartSession(StartSession),
    SendMessage(SendMessage),
    ReadSession(ReadSession),
    ListSessions(ListSessions),
    StopSession(StopSession),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartSession {
    pub workspace: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendMessage {
    pub session_id: String,
    pub text: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadSession {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListSessions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default)]
    pub include_owner: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopSession {
    pub session_id: String,
}

impl Operation {
    pub fn name(&self) -> &'static str {
        match self {
            Operation::StartSession(_) => "start_session",
            Operation::SendMessage(_) => "send_message",
            Operation::ReadSession(_) => "read_session",
            Operation::ListSessions(_) => "list_sessions",
            Operation::StopSession(_) => "stop_session",
        }
    }
    /// Checked when queued and again by the branch before it acts.
    pub fn validate(&self) -> Result<(), AppCommandError> {
        let ok = match self {
            Operation::StartSession(a) => {
                identifier_valid(&a.workspace)
                    && text_valid(&a.text)
                    && a.text.chars().count() <= MAX_START_CHARS
                    && a.title.as_deref().is_none_or(|t| {
                        let t = t.trim();
                        !t.is_empty() && t.chars().count() <= 160 && !t.chars().any(char::is_control)
                    })
                    && a.fork_from.as_deref().is_none_or(identifier_valid)
            }
            Operation::SendMessage(a) => identifier_valid(&a.session_id) && text_valid(&a.text),
            Operation::ReadSession(a) => {
                identifier_valid(&a.session_id)
                    && a.limit.is_none_or(|n| (1..=100).contains(&n))
                    && a.cursor.as_deref().is_none_or(identifier_valid)
            }
            Operation::ListSessions(a) => {
                a.limit.is_none_or(|n| (1..=100).contains(&n))
                    && a.cursor.as_deref().is_none_or(identifier_valid)
            }
            Operation::StopSession(a) => identifier_valid(&a.session_id),
        };
        if ok {
            Ok(())
        } else {
            Err(AppCommandError::invalid_input("Invalid session operation"))
        }
    }
}

/// Only an authenticated pull request can produce this; it is not deserializable.
pub struct VerifiedBranch {
    branch_id: String,
}
impl VerifiedBranch {
    pub fn id(&self) -> &str {
        &self.branch_id
    }
}

/// One-time credential text; never stored, logged or serialized.
pub struct Credential {
    pub branch_id: String,
    pub secret: String,
}

#[derive(Serialize, FromQueryResult, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ItemView {
    pub item_id: String,
    pub branch_id: String,
    pub client_id: String,
    pub operation: String,
    pub status: String,
    #[serde(skip)]
    pub result_text: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
impl ItemView {
    /// For headquarters screens and tools: the item with the branch's answer.
    pub fn json(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "result".into(),
                self.result().unwrap_or(serde_json::Value::Null),
            );
        }
        value
    }
    /// The branch's answer, once there is one.
    pub fn result(&self) -> Option<serde_json::Value> {
        self.result_text
            .as_deref()
            .and_then(|t| serde_json::from_str(t).ok())
    }
}

/// What a branch receives. `delivery_token` is the only way to answer it.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Claim {
    pub item_id: String,
    pub client_id: String,
    #[serde(flatten)]
    pub operation: Operation,
    pub delivery_token: String,
}

fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Branch queue storage is unavailable")
}
fn denied() -> AppCommandError {
    AppCommandError::permission_denied("Branch queue credentials are invalid")
}
fn sql(query: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}
fn stamp(t: DateTime<Utc>) -> String {
    // One fixed format so string comparison orders like time.
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn tag(secret: &str) -> Tag {
    let mut tag = Tag::new_from_slice(DOMAIN).expect("HMAC accepts any key length");
    tag.update(secret.as_bytes());
    tag
}
fn digest(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}
fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

const ITEM_COLUMNS: &str = "item_id,branch_id,client_id,operation,status,\
    result AS result_text,created_at,updated_at";

/// Makes (or replaces) the branch's pull credential. The branch's old
/// credential stops working at once.
pub async fn create_credential(
    db: &DatabaseConnection,
    branch_id: &str,
) -> Result<Credential, AppCommandError> {
    let branch = uuid::Uuid::parse_str(branch_id)
        .map_err(|_| AppCommandError::invalid_input("Invalid branch identity"))?
        .to_string();
    let secret = random_secret();
    let hash = URL_SAFE_NO_PAD.encode(tag(&secret).finalize().into_bytes());
    let changed = db
        .execute(sql(
            "INSERT INTO hall_pull_credential (branch_id,credential_hash,created_at) \
             SELECT id,?,? FROM hall_branch WHERE id=? \
             ON CONFLICT(branch_id) DO UPDATE SET credential_hash=excluded.credential_hash,\
             receiver_id=NULL,lease_expires_at=NULL,created_at=excluded.created_at",
            vec![hash.into(), stamp(Utc::now()).into(), branch.clone().into()],
        ))
        .await
        .map_err(storage)?;
    if changed.rows_affected() != 1 {
        return Err(AppCommandError::not_found("Branch is not registered"));
    }
    Ok(Credential {
        branch_id: branch,
        secret,
    })
}

/// A disabled branch cannot pull, so disabling it cuts the queue off.
pub async fn authenticate(
    db: &DatabaseConnection,
    branch_id: &str,
    secret: &str,
) -> Result<VerifiedBranch, AppCommandError> {
    let branch = uuid::Uuid::parse_str(branch_id)
        .map_err(|_| denied())?
        .to_string();
    if secret.len() != 43
        || URL_SAFE_NO_PAD
            .decode(secret)
            .map_or(true, |v| v.len() != 32)
    {
        return Err(denied());
    }
    let row = db
        .query_one(sql(
            "SELECT c.credential_hash AS hash,b.enabled AS enabled FROM hall_pull_credential c \
             JOIN hall_branch b ON b.id=c.branch_id WHERE c.branch_id=?",
            vec![branch.clone().into()],
        ))
        .await
        .map_err(storage)?;
    let (stored, enabled) = match &row {
        Some(r) => (
            r.try_get::<String>("", "hash").map_err(storage)?,
            r.try_get::<bool>("", "enabled").map_err(storage)?,
        ),
        None => (String::new(), false),
    };
    let expected = URL_SAFE_NO_PAD
        .decode(&stored)
        .ok()
        .filter(|v| v.len() == 32)
        .unwrap_or_else(|| vec![0u8; 32]);
    if tag(secret).verify_slice(&expected).is_err() || !enabled {
        return Err(denied());
    }
    Ok(VerifiedBranch { branch_id: branch })
}

/// Queues one operation for a branch. The same `client_id` with the same
/// content returns the original item; with different content it is a conflict.
pub async fn enqueue(
    db: &DatabaseConnection,
    branch_id: &str,
    client_id: &str,
    operation: Operation,
) -> Result<ItemView, AppCommandError> {
    let branch = uuid::Uuid::parse_str(branch_id)
        .map_err(|_| AppCommandError::invalid_input("Invalid branch identity"))?
        .to_string();
    if !identifier_valid(client_id) {
        return Err(AppCommandError::invalid_input("Invalid client identity"));
    }
    operation.validate()?;
    let args = serde_json::to_string(&operation).map_err(storage)?;
    let hash = digest(&format!("{branch}\0{client_id}\0{args}"));
    let now = stamp(Utc::now());
    let tx = db.begin().await.map_err(storage)?;
    // Insertion and the enabled and backlog checks share one statement.
    tx.execute(sql(
        "INSERT INTO hall_pull_item \
         (item_id,branch_id,client_id,request_hash,operation,args,status,created_at,updated_at) \
         SELECT ?,?,?,?,?,?,'queued',?,? WHERE EXISTS \
         (SELECT 1 FROM hall_branch WHERE id=? AND enabled=1) \
         AND (SELECT COUNT(*) FROM hall_pull_item WHERE branch_id=? AND status='queued') < ? \
         ON CONFLICT(branch_id,client_id) DO NOTHING",
        vec![
            uuid::Uuid::new_v4().to_string().into(),
            branch.clone().into(),
            client_id.into(),
            hash.clone().into(),
            operation.name().into(),
            args.into(),
            now.clone().into(),
            now.into(),
            branch.clone().into(),
            branch.clone().into(),
            MAX_QUEUED_PER_BRANCH.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    let stored = tx
        .query_one(sql(
            "SELECT request_hash,item_id FROM hall_pull_item WHERE branch_id=? AND client_id=?",
            vec![branch.clone().into(), client_id.into()],
        ))
        .await
        .map_err(storage)?
        .ok_or_else(|| {
            AppCommandError::permission_denied("Branch is unavailable, disabled or has a full queue")
        })?;
    if stored.try_get::<String>("", "request_hash").map_err(storage)? != hash {
        return Err(AppCommandError::already_exists(
            "Client identity already belongs to different work",
        ));
    }
    let id: String = stored.try_get("", "item_id").map_err(storage)?;
    let view = view_in(&tx, &branch, &id).await?;
    tx.commit().await.map_err(storage)?;
    Ok(view)
}

async fn view_in<C: ConnectionTrait>(
    db: &C,
    branch: &str,
    item: &str,
) -> Result<ItemView, AppCommandError> {
    ItemView::find_by_statement(sql(
        &format!("SELECT {ITEM_COLUMNS} FROM hall_pull_item WHERE branch_id=? AND item_id=?"),
        vec![branch.into(), item.into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .ok_or_else(|| AppCommandError::not_found("Queued work not found"))
}

/// Current state of one queued item, after settling anything that timed out.
pub async fn item(
    db: &DatabaseConnection,
    branch_id: &str,
    item_id: &str,
) -> Result<ItemView, AppCommandError> {
    sweep(db, Utc::now()).await?;
    view_in(db, branch_id, item_id).await
}

/// Newest first; for the headquarters session list.
pub async fn items(
    db: &DatabaseConnection,
    branch_id: &str,
    limit: u32,
) -> Result<Vec<ItemView>, AppCommandError> {
    sweep(db, Utc::now()).await?;
    ItemView::find_by_statement(sql(
        &format!(
            "SELECT {ITEM_COLUMNS} FROM hall_pull_item WHERE branch_id=? \
             ORDER BY created_at DESC,item_id LIMIT ?"
        ),
        vec![branch_id.into(), i64::from(limit.min(200)).into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Untaken work expires; taken work nobody answered becomes `uncertain`.
/// Neither is ever handed out again.
pub async fn sweep(db: &DatabaseConnection, now: DateTime<Utc>) -> Result<(), AppCommandError> {
    sweep_in(db, now).await
}
async fn sweep_in<C: ConnectionTrait>(db: &C, now: DateTime<Utc>) -> Result<(), AppCommandError> {
    db.execute(sql(
        "UPDATE hall_pull_item SET status='expired',updated_at=? \
         WHERE status='queued' AND created_at<?",
        vec![
            stamp(now).into(),
            stamp(now - Duration::seconds(QUEUED_EXPIRES_SECONDS)).into(),
        ],
    ))
    .await
    .map_err(storage)?;
    db.execute(sql(
        "UPDATE hall_pull_item SET status='uncertain',updated_at=? \
         WHERE status='claimed' AND claimed_at<?",
        vec![
            stamp(now).into(),
            stamp(now - Duration::seconds(UNCERTAIN_AFTER_SECONDS)).into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// Hands out the oldest queued item, or `None`. Only one receiver holds a
/// branch's queue at a time; each ask renews its lease.
pub async fn claim(
    db: &DatabaseConnection,
    branch: &VerifiedBranch,
    receiver_id: &str,
) -> Result<Option<Claim>, AppCommandError> {
    claim_at(db, branch, receiver_id, Utc::now()).await
}

pub(super) async fn claim_at(
    db: &DatabaseConnection,
    branch: &VerifiedBranch,
    receiver_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<Claim>, AppCommandError> {
    if !identifier_valid(receiver_id) {
        return Err(AppCommandError::invalid_input("Invalid receiver identity"));
    }
    let tx = db.begin().await.map_err(storage)?;
    sweep_in(&tx, now).await?;
    // The lease update is the first write, so it also takes the SQLite lock.
    let leased = tx
        .execute(sql(
            "UPDATE hall_pull_credential SET receiver_id=?,lease_expires_at=? \
             WHERE branch_id=? AND (receiver_id IS NULL OR receiver_id=? OR lease_expires_at<=?)",
            vec![
                receiver_id.into(),
                stamp(now + Duration::seconds(LEASE_SECONDS)).into(),
                branch.id().into(),
                receiver_id.into(),
                stamp(now).into(),
            ],
        ))
        .await
        .map_err(storage)?;
    if leased.rows_affected() != 1 {
        return Err(AppCommandError::already_exists(
            "Another receiver already holds this branch's queue",
        ));
    }
    let row = tx
        .query_one(sql(
            "SELECT item_id,client_id,args FROM hall_pull_item \
             WHERE branch_id=? AND status='queued' ORDER BY created_at,item_id LIMIT 1",
            vec![branch.id().into()],
        ))
        .await
        .map_err(storage)?;
    let Some(row) = row else {
        tx.commit().await.map_err(storage)?;
        return Ok(None);
    };
    let item_id: String = row.try_get("", "item_id").map_err(storage)?;
    let client_id: String = row.try_get("", "client_id").map_err(storage)?;
    let args: String = row.try_get("", "args").map_err(storage)?;
    let operation: Operation = serde_json::from_str(&args).map_err(storage)?;
    let token = random_secret();
    let taken = tx
        .execute(sql(
            "UPDATE hall_pull_item SET status='claimed',delivery_hash=?,claimed_at=?,updated_at=? \
             WHERE item_id=? AND status='queued'",
            vec![
                digest(&token).into(),
                stamp(now).into(),
                stamp(now).into(),
                item_id.clone().into(),
            ],
        ))
        .await
        .map_err(storage)?;
    tx.commit().await.map_err(storage)?;
    if taken.rows_affected() != 1 {
        return Ok(None);
    }
    Ok(Some(Claim {
        item_id,
        client_id,
        operation,
        delivery_token: token,
    }))
}

/// The branch's answer. Only the holder of the delivery token may give it.
/// The same answer twice is accepted without effect; a different second
/// answer is a conflict. A late answer to an `uncertain` item settles it.
pub async fn reply(
    db: &DatabaseConnection,
    branch: &VerifiedBranch,
    item_id: &str,
    delivery_token: &str,
    result: &serde_json::Value,
    is_error: bool,
) -> Result<ItemView, AppCommandError> {
    let text = serde_json::to_string(result).map_err(storage)?;
    if text.len() > MAX_RESULT_BYTES {
        return Err(AppCommandError::invalid_input("Answer is too large"));
    }
    let status = if is_error { "failed" } else { "done" };
    let tx = db.begin().await.map_err(storage)?;
    let changed = tx
        .execute(sql(
            "UPDATE hall_pull_item SET status=?,result=?,updated_at=? \
             WHERE branch_id=? AND item_id=? AND delivery_hash=? \
             AND status IN ('claimed','uncertain')",
            vec![
                status.into(),
                text.clone().into(),
                stamp(Utc::now()).into(),
                branch.id().into(),
                item_id.into(),
                digest(delivery_token).into(),
            ],
        ))
        .await
        .map_err(storage)?;
    let current = view_in(&tx, branch.id(), item_id).await?;
    if changed.rows_affected() != 1 {
        let proven = tx
            .query_one(sql(
                "SELECT 1 FROM hall_pull_item WHERE item_id=? AND delivery_hash=?",
                vec![item_id.into(), digest(delivery_token).into()],
            ))
            .await
            .map_err(storage)?
            .is_some();
        if !proven {
            return Err(denied());
        }
        // Already answered: the same answer is a harmless repeat.
        if current.status == status && current.result_text.as_deref() == Some(text.as_str()) {
            tx.commit().await.map_err(storage)?;
            return Ok(current);
        }
        return Err(AppCommandError::already_exists(
            "This work was already answered",
        ));
    }
    tx.commit().await.map_err(storage)?;
    Ok(current)
}
