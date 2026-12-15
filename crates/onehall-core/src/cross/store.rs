//! SQL for identity, peers, grants, the inbound queue, the outbox and the
//! audit trail. No process or network here.
use super::model::*;
use super::{MAX_HOPS, RATE_LIMIT_PER_MINUTE};
use crate::error::HallError;
use chrono::{Duration, SecondsFormat, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, FromQueryResult, Statement, TransactionTrait,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub fn storage(_: impl std::fmt::Display) -> HallError {
    HallError::io_error("Cross-hall storage is unavailable")
}
pub(super) fn sql(q: &str, v: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, q, v)
}
pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ---------------------------------------------------------------- identity

#[derive(Clone, Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub hall_id: String,
    pub name: String,
    pub role: String,
    pub queue_paused: bool,
}

pub async fn identity<C: ConnectionTrait>(db: &C) -> Result<Option<Identity>, HallError> {
    Identity::find_by_statement(sql(
        "SELECT hall_id,name,role,queue_paused FROM hall_cross_identity WHERE id=1",
        vec![],
    ))
    .one(db)
    .await
    .map_err(storage)
}

pub fn name_valid(name: &str) -> bool {
    (1..=40).contains(&name.chars().count())
        && !name.chars().any(|c| c.is_control() || c == '/')
        && name.trim() == name
}

/// Creates the identity on first call; later calls rename and may change the
/// role. The hall id never changes.
pub async fn set_identity(
    db: &DatabaseConnection,
    name: &str,
    role: &str,
) -> Result<Identity, HallError> {
    if !name_valid(name) || !["hq", "branch"].contains(&role) {
        return Err(invalid("A hall name (1-40 characters, no slash) and a role (hq or branch) are required"));
    }
    match identity(db).await? {
        Some(_) => db
            .execute(sql(
                "UPDATE hall_cross_identity SET name=?, role=? WHERE id=1",
                vec![name.into(), role.into()],
            ))
            .await
            .map_err(storage)?,
        None => db
            .execute(sql(
                "INSERT INTO hall_cross_identity(id,hall_id,name,role,queue_paused,created_at) VALUES(1,?,?,?,0,?)",
                vec![uuid().into(), name.into(), role.into(), now().into()],
            ))
            .await
            .map_err(storage)?,
    };
    audit(db, Audit::admin("identity_set", &format!("{name} as {role}"))).await?;
    identity(db).await?.ok_or_else(|| storage("identity"))
}

pub async fn set_queue_paused(db: &DatabaseConnection, paused: bool) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_identity SET queue_paused=? WHERE id=1",
        vec![paused.into()],
    ))
    .await
    .map_err(storage)?;
    audit(db, Audit::admin(if paused { "queue_paused" } else { "queue_resumed" }, "")).await?;
    Ok(())
}

// ------------------------------------------------------------------- peers

fn hash(secret: &str) -> String {
    format!("{:x}", Sha256::digest(format!("onehall-cross-peer:{secret}")))
}

#[derive(Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    pub hall_id: String,
    pub name: String,
    pub enabled: bool,
    pub created_at: String,
}

/// Headquarters: accept a branch. The secret is returned once.
pub async fn register_peer(
    db: &DatabaseConnection,
    name: &str,
) -> Result<(String, String), HallError> {
    if !name_valid(name) {
        return Err(invalid("A hall name (1-40 characters, no slash) is required"));
    }
    if identity(db).await?.is_some_and(|i| i.name == name) {
        return Err(invalid("That name is this hall's own"));
    }
    let id = uuid();
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    db.execute(sql(
        "INSERT INTO hall_cross_peer(hall_id,name,credential_hash,enabled,created_at) VALUES(?,?,?,1,?)",
        vec![id.clone().into(), name.into(), hash(&secret).into(), now().into()],
    ))
    .await
    .map_err(|_| HallError::already_exists("A branch with that name exists"))?;
    audit(db, Audit::admin("peer_registered", name)).await?;
    Ok((id, secret))
}

pub async fn list_peers(db: &DatabaseConnection) -> Result<Vec<Peer>, HallError> {
    Peer::find_by_statement(sql(
        "SELECT hall_id,name,enabled,created_at FROM hall_cross_peer ORDER BY name",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn set_peer_enabled(
    db: &DatabaseConnection,
    hall_id: &str,
    enabled: bool,
) -> Result<(), HallError> {
    let n = db
        .execute(sql(
            "UPDATE hall_cross_peer SET enabled=? WHERE hall_id=?",
            vec![enabled.into(), hall_id.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    if n != 1 {
        return Err(HallError::not_found("No such branch"));
    }
    audit(db, Audit::admin(if enabled { "peer_enabled" } else { "peer_disabled" }, hall_id)).await?;
    Ok(())
}

/// The branch's `(id, name)` when `secret` is the one issued for `hall_id`.
pub async fn authenticate_peer(
    db: &DatabaseConnection,
    hall_id: &str,
    secret: &str,
) -> Result<Option<(String, String)>, HallError> {
    let row = db
        .query_one(sql(
            "SELECT name,credential_hash FROM hall_cross_peer WHERE hall_id=? AND enabled=1",
            vec![hall_id.into()],
        ))
        .await
        .map_err(storage)?;
    let Some(row) = row else { return Ok(None) };
    let stored: String = row.try_get("", "credential_hash").map_err(storage)?;
    let given = hash(secret);
    let same = stored.len() == given.len()
        && stored.bytes().zip(given.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    Ok(same.then(|| (hall_id.to_owned(), row.try_get("", "name").unwrap_or_default())))
}

// -------------------------------------------------------------------- link

#[derive(Clone, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub hq_url: String,
    pub hall_id: String,
    #[serde(skip)]
    pub secret: String,
    pub enabled: bool,
}

pub async fn save_link(
    db: &DatabaseConnection,
    hq_url: &str,
    hall_id: &str,
    secret: &str,
) -> Result<(), HallError> {
    let url = url::Url::parse(hq_url).map_err(|_| invalid("The headquarters address is not a URL"))?;
    if !["ws", "wss"].contains(&url.scheme()) {
        return Err(invalid("The headquarters address must start with ws:// or wss://"));
    }
    if hall_id.is_empty() || secret.is_empty() {
        return Err(invalid("The hall id and secret are required"));
    }
    db.execute(sql(
        "INSERT INTO hall_cross_link(id,hq_url,hall_id,secret,enabled,updated_at) VALUES(1,?,?,?,1,?) \
         ON CONFLICT(id) DO UPDATE SET hq_url=excluded.hq_url,hall_id=excluded.hall_id,\
         secret=excluded.secret,enabled=1,updated_at=excluded.updated_at",
        vec![hq_url.into(), hall_id.into(), secret.into(), now().into()],
    ))
    .await
    .map_err(storage)?;
    audit(db, Audit::admin("link_saved", hq_url)).await?;
    Ok(())
}

pub async fn load_link(db: &DatabaseConnection) -> Result<Option<Link>, HallError> {
    Link::find_by_statement(sql(
        "SELECT hq_url,hall_id,secret,enabled FROM hall_cross_link WHERE id=1",
        vec![],
    ))
    .one(db)
    .await
    .map_err(storage)
}

// ------------------------------------------------------------------ grants

pub const TIERS: [&str; 2] = ["all", "workspace"];

#[derive(Serialize, FromQueryResult, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub grant_id: String,
    /// The hall id, or `name:<name>` while the hall's id is not known yet.
    pub hall_key: String,
    /// The hall's name as last seen; a label, not the key.
    pub origin_hall: String,
    pub origin_member: String,
    pub tier: String,
    pub enabled: bool,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub revoked_at: Option<String>,
}

const GRANT_COLS: &str =
    "grant_id,hall_key,origin_hall,origin_member,tier,enabled,revision,created_at,updated_at,revoked_at";

/// Notes that a frame from `hall_id` arrived under `name`: keeps the table of
/// known halls, refreshes the label of that hall's grants (a rename keeps
/// them) and adopts grants made by name before the id was known.
pub async fn learn_hall<C: ConnectionTrait>(db: &C, hall_id: &str, name: &str) -> Result<(), HallError> {
    if hall_id.is_empty() || name.is_empty() {
        return Ok(());
    }
    db.execute(sql(
        "INSERT INTO hall_cross_known(hall_id,name,seen_at) VALUES(?,?,?) \
         ON CONFLICT(hall_id) DO UPDATE SET name=excluded.name,seen_at=excluded.seen_at",
        vec![hall_id.into(), name.into(), now().into()],
    ))
    .await
    .map_err(storage)?;
    db.execute(sql(
        "UPDATE hall_cross_grant SET origin_hall=? WHERE hall_key=? AND origin_hall<>?",
        vec![name.into(), hall_id.into(), name.into()],
    ))
    .await
    .map_err(storage)?;
    // Adopt unresolved rows; a row that would collide with an existing one stays.
    db.execute(sql(
        "UPDATE OR IGNORE hall_cross_grant SET hall_key=? WHERE hall_key=?",
        vec![hall_id.into(), format!("name:{name}").into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// A hall's id from what is known here: a registered branch, a hall seen on
/// the link, or an id given as is. `None` for a name nobody has shown yet.
pub async fn resolve_hall<C: ConnectionTrait>(db: &C, name_or_id: &str) -> Result<Option<(String, String)>, HallError> {
    for q in [
        "SELECT hall_id,name FROM hall_cross_peer WHERE hall_id=?1 OR name=?1",
        "SELECT hall_id,name FROM hall_cross_known WHERE hall_id=?1 OR name=?1 ORDER BY seen_at DESC",
    ] {
        if let Some(r) = db.query_one(sql(q, vec![name_or_id.into()])).await.map_err(storage)? {
            return Ok(Some((
                r.try_get("", "hall_id").map_err(storage)?,
                r.try_get("", "name").map_err(storage)?,
            )));
        }
    }
    if let Some(me) = identity(db).await? {
        if me.hall_id == name_or_id || me.name == name_or_id {
            return Ok(Some((me.hall_id, me.name)));
        }
    }
    Ok(None)
}

/// Allow a hall (all its members with `*`) to send work here, at `tier`.
/// `origin_hall` is a name or an id. Granting again after a revoke switches it
/// back on and sets the tier.
pub async fn grant(
    db: &DatabaseConnection,
    origin_hall: &str,
    origin_member: Option<&str>,
    tier: Option<&str>,
) -> Result<Grant, HallError> {
    let member = origin_member.filter(|m| !m.is_empty()).unwrap_or("*");
    let tier = tier.filter(|t| !t.is_empty()).unwrap_or("all");
    if origin_hall.trim().is_empty() || origin_hall.chars().count() > 100 || member.chars().count() > 80 {
        return Err(invalid("An origin hall is required"));
    }
    if !TIERS.contains(&tier) {
        return Err(invalid("The tier is \"all\" or \"workspace\""));
    }
    let (key, label) = match resolve_hall(db, origin_hall.trim()).await? {
        Some(found) => found,
        None => (format!("name:{}", origin_hall.trim()), origin_hall.trim().to_owned()),
    };
    let t = now();
    db.execute(sql(
        "INSERT INTO hall_cross_grant(grant_id,hall_key,origin_hall,origin_member,tier,enabled,revision,created_at,updated_at) \
         VALUES(?,?,?,?,?,1,1,?,?) ON CONFLICT(hall_key,origin_member) DO UPDATE SET enabled=1,\
         tier=excluded.tier,origin_hall=excluded.origin_hall,\
         revoked_at=NULL,revision=revision+1,updated_at=excluded.updated_at",
        vec![uuid().into(), key.clone().into(), label.clone().into(), member.into(), tier.into(), t.clone().into(), t.into()],
    ))
    .await
    .map_err(storage)?;
    audit(db, Audit::admin_for("grant_added", &label, member).reason(&format!("tier {tier}"))).await?;
    Grant::find_by_statement(sql(
        &format!("SELECT {GRANT_COLS} FROM hall_cross_grant WHERE hall_key=? AND origin_member=?"),
        vec![key.into(), member.into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .ok_or_else(|| storage("grant"))
}

pub async fn revoke(
    db: &DatabaseConnection,
    grant_id: &str,
    expected_revision: i64,
) -> Result<Grant, HallError> {
    let t = now();
    let n = db
        .execute(sql(
            "UPDATE hall_cross_grant SET enabled=0,revoked_at=?,revision=revision+1,updated_at=? \
             WHERE grant_id=? AND revision=? AND enabled=1",
            vec![t.clone().into(), t.into(), grant_id.into(), expected_revision.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    if n != 1 {
        return Err(conflict());
    }
    let g = Grant::find_by_statement(sql(
        &format!("SELECT {GRANT_COLS} FROM hall_cross_grant WHERE grant_id=?"),
        vec![grant_id.into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .ok_or_else(|| storage("grant"))?;
    audit(db, Audit::admin_for("grant_revoked", &g.origin_hall, &g.origin_member)).await?;
    Ok(g)
}

pub async fn list_grants(db: &DatabaseConnection) -> Result<Vec<Grant>, HallError> {
    Grant::find_by_statement(sql(
        &format!("SELECT {GRANT_COLS} FROM hall_cross_grant ORDER BY origin_hall,origin_member"),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// The tier work from this sender is allowed at, or `None` without a grant.
/// A grant for the member itself wins over the hall-wide one. A grant made by
/// name before the hall's id was known still matches by name.
async fn granted<C: ConnectionTrait>(
    db: &C,
    hall_id: &str,
    hall: &str,
    member: &str,
) -> Result<Option<String>, HallError> {
    let row = db
        .query_one(sql(
            "SELECT tier FROM hall_cross_grant WHERE enabled=1 \
             AND (hall_key=?1 OR hall_key='name:'||?2) AND origin_member IN ('*',?3) \
             ORDER BY (origin_member='*') ASC, (hall_key=?1) DESC LIMIT 1",
            vec![hall_id.into(), hall.into(), member.into()],
        ))
        .await
        .map_err(storage)?;
    Ok(row.and_then(|r| r.try_get::<String>("", "tier").ok()))
}

/// Renames a registered branch; its grants keep working because they are
/// keyed by its id.
pub async fn rename_peer(db: &DatabaseConnection, hall_id: &str, name: &str) -> Result<(), HallError> {
    if !name_valid(name) {
        return Err(invalid("A hall name (1-40 characters, no slash) is required"));
    }
    if identity(db).await?.is_some_and(|i| i.name == name) {
        return Err(invalid("That name is this hall's own"));
    }
    let n = db
        .execute(sql("UPDATE hall_cross_peer SET name=? WHERE hall_id=?", vec![name.into(), hall_id.into()]))
        .await
        .map_err(|_| HallError::already_exists("A branch with that name exists"))?
        .rows_affected();
    if n != 1 {
        return Err(HallError::not_found("No such branch"));
    }
    db.execute(sql("UPDATE hall_cross_grant SET origin_hall=? WHERE hall_key=?", vec![name.into(), hall_id.into()]))
        .await
        .map_err(storage)?;
    audit(db, Audit::admin("peer_renamed", name)).await?;
    Ok(())
}

// ------------------------------------------------------------------- audit

#[derive(Default, Clone)]
pub struct Audit {
    pub direction: &'static str,
    pub event: String,
    pub origin_hall: String,
    pub origin_member: String,
    pub target_hall: String,
    pub target_member: String,
    pub request_id: String,
    pub hops: i64,
    pub decision: String,
    pub reason: String,
}
impl Audit {
    pub fn admin(event: &str, reason: &str) -> Self {
        Self {
            direction: "admin",
            event: event.into(),
            decision: "ok".into(),
            reason: reason.into(),
            ..Self::default()
        }
    }
    pub fn admin_for(event: &str, hall: &str, member: &str) -> Self {
        Self { origin_hall: hall.into(), origin_member: member.into(), ..Self::admin(event, "") }
    }
    pub fn reason(mut self, reason: &str) -> Self {
        self.reason = reason.into();
        self
    }
}

#[derive(Serialize, FromQueryResult, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AuditRow {
    pub audit_id: i64,
    pub at: String,
    pub direction: String,
    pub event: String,
    pub origin_hall: String,
    pub origin_member: String,
    pub target_hall: String,
    pub target_member: String,
    pub request_id: String,
    pub hops: i64,
    pub decision: String,
    pub reason: String,
}

pub async fn audit<C: ConnectionTrait>(db: &C, a: Audit) -> Result<(), HallError> {
    db.execute(sql(
        "INSERT INTO hall_cross_audit(at,direction,event,origin_hall,origin_member,target_hall,\
         target_member,request_id,hops,decision,reason) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            now().into(),
            a.direction.into(),
            a.event.into(),
            a.origin_hall.into(),
            a.origin_member.into(),
            a.target_hall.into(),
            a.target_member.into(),
            a.request_id.into(),
            a.hops.into(),
            a.decision.into(),
            a.reason.chars().take(300).collect::<String>().into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

pub async fn list_audit(
    db: &DatabaseConnection,
    request_id: Option<&str>,
    limit: i64,
) -> Result<Vec<AuditRow>, HallError> {
    let limit = limit.clamp(1, 500);
    AuditRow::find_by_statement(sql(
        "SELECT audit_id,at,direction,event,origin_hall,origin_member,target_hall,target_member,\
         request_id,hops,decision,reason FROM hall_cross_audit WHERE (?1 IS NULL OR request_id=?1) \
         ORDER BY audit_id DESC LIMIT ?2",
        vec![request_id.map(str::to_owned).into(), limit.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

// ------------------------------------------------------------------- queue

#[derive(Clone, Serialize, FromQueryResult, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub item_id: String,
    pub origin_hall: String,
    pub origin_member: String,
    pub request_id: String,
    pub hops: i64,
    pub mode: String,
    pub target_member: Option<String>,
    pub title: String,
    pub body: String,
    pub files: String,
    pub parent_item: Option<String>,
    pub position: i64,
    pub status: String,
    pub revision: i64,
    pub task_id: Option<String>,
    pub result: String,
    pub result_files: String,
    pub update_acked: bool,
    /// What the work may do here: set by the grant that let it in.
    pub tier: String,
    /// Attached files still on their way: while there are any, the item waits.
    pub files_pending: i64,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
}
pub const ITEM_COLS: &str = "item_id,origin_hall,origin_member,request_id,hops,mode,target_member,\
    title,body,files,parent_item,position,status,revision,task_id,result,result_files,update_acked,\
    tier,files_pending,created_at,updated_at,finished_at";

pub async fn get_item<C: ConnectionTrait>(db: &C, item_id: &str) -> Result<Item, HallError> {
    Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE item_id=?"),
        vec![item_id.into()],
    ))
    .one(db)
    .await
    .map_err(storage)?
    .ok_or_else(|| HallError::not_found("No such queue item"))
}

pub async fn item_by_request<C: ConnectionTrait>(
    db: &C,
    origin_hall: &str,
    request_id: &str,
) -> Result<Option<Item>, HallError> {
    Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE origin_hall=? AND request_id=?"),
        vec![origin_hall.into(), request_id.into()],
    ))
    .one(db)
    .await
    .map_err(storage)
}

pub async fn item_by_task(db: &DatabaseConnection, task_id: &str) -> Result<Option<Item>, HallError> {
    Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE task_id=?"),
        vec![task_id.into()],
    ))
    .one(db)
    .await
    .map_err(storage)
}

pub async fn list_items(
    db: &DatabaseConnection,
    active_only: bool,
    limit: i64,
) -> Result<Vec<Item>, HallError> {
    let filter = if active_only {
        "WHERE status IN ('queued','paused','running')"
    } else {
        ""
    };
    Item::find_by_statement(sql(
        &format!(
            "SELECT {ITEM_COLS} FROM hall_cross_queue {filter} ORDER BY \
             CASE WHEN status IN ('queued','paused','running') THEN 0 ELSE 1 END, position, created_at LIMIT ?"
        ),
        vec![limit.clamp(1, 500).into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Intake {
    Accepted(Item),
    Duplicate(Item),
    Denied { code: &'static str, reason: String },
}

/// Prefer the bound head, then the earliest enabled member with a current execution snapshot.
pub async fn default_worker(db: &DatabaseConnection) -> Result<Option<String>, HallError> {
    let row = db.query_one(sql(
        "SELECT m.member_id FROM hall_member m LEFT JOIN hall_role_binding b \
         ON b.member_id=m.member_id AND b.role='pm' WHERE m.enabled=1 AND EXISTS \
         (SELECT 1 FROM hall_execution_snapshot s WHERE s.member_id=m.member_id AND s.member_revision=m.revision) \
         ORDER BY (b.member_id IS NOT NULL) DESC,m.created_at,m.member_id LIMIT 1",
        vec![],
    )).await.map_err(storage)?;
    row.map(|r| r.try_get("", "member_id")).transpose().map_err(storage)
}

/// Resolves a member name or id to the member id, enabled members only.
pub async fn resolve_member<C: ConnectionTrait>(db: &C, name_or_id: &str) -> Result<Option<String>, HallError> {
    let rows = db
        .query_all(sql(
            "SELECT member_id FROM hall_member WHERE enabled=1 AND (member_id=?1 OR name=?1)",
            vec![name_or_id.into()],
        ))
        .await
        .map_err(storage)?;
    if rows.len() != 1 {
        return Ok(None);
    }
    Ok(rows[0].try_get::<String>("", "member_id").ok())
}

impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        self.item_id == other.item_id
    }
}
impl Eq for Item {}

/// The receiver's decision on one dispatch. Checks, in order: validity,
/// duplicate (a retry gets the existing item), hop limit, direction grant,
/// rate limit, target. Every decision is audited. Callers serialize calls so
/// the rate count and the insert cannot interleave.
pub async fn intake(
    db: &DatabaseConnection,
    local: bool,
    env: &Envelope,
) -> Result<Intake, HallError> {
    let audit_row = |event: &str, decision: &str, reason: &str| Audit {
        direction: if local { "local" } else { "in" },
        event: event.into(),
        origin_hall: env.origin_hall.clone(),
        origin_member: env.origin_member.clone(),
        target_hall: env.target_hall.clone(),
        target_member: env.target_member.clone(),
        request_id: env.request_id.clone(),
        hops: env.hops,
        decision: decision.into(),
        reason: reason.into(),
    };
    let deny = |code: &'static str, reason: &str| Intake::Denied { code, reason: reason.to_owned() };
    if let Err(e) = envelope_valid(env) {
        audit(db, audit_row("dispatch", "denied_invalid", &e.message)).await?;
        return Ok(deny("invalid", &e.message));
    }
    if let Some(existing) = item_by_request(db, &env.origin_hall, &env.request_id).await? {
        audit(db, audit_row("dispatch", "duplicate", "")).await?;
        return Ok(Intake::Duplicate(existing));
    }
    if env.hops > MAX_HOPS {
        audit(db, audit_row("dispatch", "denied_hop_limit", &format!("more than {MAX_HOPS} hops"))).await?;
        return Ok(deny("hop_limit", &format!("This request was forwarded more than {MAX_HOPS} times")));
    }
    let mut tier = "all".to_owned();
    if !local {
        learn_hall(db, &env.origin_hall_id, &env.origin_hall).await?;
        match granted(db, &env.origin_hall_id, &env.origin_hall, &env.origin_member).await? {
            Some(t) => tier = t,
            None => {
                audit(db, audit_row("dispatch", "denied_no_grant", "")).await?;
                return Ok(deny("no_grant", "This hall has not allowed work from that sender"));
            }
        }
        let since = (Utc::now() - Duration::seconds(60)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let recent: i64 = db
            .query_one(sql(
                "SELECT COUNT(*) AS n FROM hall_cross_audit WHERE direction='in' AND event='dispatch' \
                 AND decision='accepted' AND origin_hall=? AND origin_member=? AND at>?",
                vec![env.origin_hall.clone().into(), env.origin_member.clone().into(), since.into()],
            ))
            .await
            .map_err(storage)?
            .ok_or_else(|| storage("count"))?
            .try_get("", "n")
            .map_err(storage)?;
        if recent >= RATE_LIMIT_PER_MINUTE {
            audit(db, audit_row("dispatch", "denied_rate_limit", &format!("{RATE_LIMIT_PER_MINUTE} a minute"))).await?;
            return Ok(deny("rate_limited", &format!("At most {RATE_LIMIT_PER_MINUTE} requests a minute from one source")));
        }
    }
    let target = if env.target_member.trim().is_empty() {
        None
    } else {
        match resolve_member(db, env.target_member.trim()).await? {
            Some(id) => Some(id),
            None => {
                audit(db, audit_row("dispatch", "denied_unknown_target", &env.target_member)).await?;
                return Ok(deny("unknown_target", "No such enabled member here"));
            }
        }
    };
    let t = now();
    let item_id = uuid();
    let tx = db.begin().await.map_err(storage)?;
    // Compute the next position in the first write, so concurrent outbox writes
    // cannot invalidate a deferred SQLite read snapshot before the insert.
    tx.execute(sql(
        "INSERT INTO hall_cross_queue(item_id,origin_hall,origin_member,request_id,hops,mode,target_member,\
         title,body,files,parent_item,position,status,revision,tier,files_pending,created_at,updated_at) \
         VALUES(?,?,?,?,?,?,?,?,?,'[]',NULL,(SELECT COALESCE(MAX(position),0)+1 FROM hall_cross_queue),'queued',1,?,?,?,?)",
        vec![
            item_id.clone().into(),
            env.origin_hall.clone().into(),
            env.origin_member.clone().into(),
            env.request_id.clone().into(),
            env.hops.into(),
            env.mode.as_str().into(),
            target.into(),
            env.title.trim().into(),
            env.body.clone().into(),
            tier.clone().into(),
            (env.files.len() as i64).into(),
            t.clone().into(),
            t.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    audit(&tx, audit_row("dispatch", "accepted", &format!("tier {tier}"))).await?;
    tx.commit().await.map_err(storage)?;
    Ok(Intake::Accepted(get_item(db, &item_id).await?))
}

pub async fn set_item_files(db: &DatabaseConnection, item_id: &str, files_json: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_queue SET files=? WHERE item_id=?",
        vec![files_json.into(), item_id.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// Edit title and body of a waiting item.
pub async fn edit_item(
    db: &DatabaseConnection,
    item_id: &str,
    expected_revision: i64,
    title: &str,
    body: &str,
) -> Result<Item, HallError> {
    let probe = Envelope {
        origin_hall_id: String::new(),
        request_id: "x".into(),
        origin_hall: String::new(),
        origin_member: "x".into(),
        target_hall: String::new(),
        target_member: String::new(),
        hops: 0,
        mode: Mode::Queue,
        title: title.into(),
        body: body.into(),
        files: vec![],
    };
    envelope_valid(&probe)?;
    let n = db
        .execute(sql(
            "UPDATE hall_cross_queue SET title=?,body=?,revision=revision+1,updated_at=? \
             WHERE item_id=? AND revision=? AND status IN ('queued','paused')",
            vec![title.trim().into(), body.into(), now().into(), item_id.into(), expected_revision.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    if n != 1 {
        return Err(conflict());
    }
    audit(db, Audit { direction: "admin", event: "item_edited".into(), request_id: item_id.into(), decision: "ok".into(), ..Audit::default() }).await?;
    get_item(db, item_id).await
}

pub async fn set_item_paused(
    db: &DatabaseConnection,
    item_id: &str,
    expected_revision: i64,
    paused: bool,
) -> Result<Item, HallError> {
    let (from, to) = if paused { ("queued", "paused") } else { ("paused", "queued") };
    let n = db
        .execute(sql(
            "UPDATE hall_cross_queue SET status=?,revision=revision+1,updated_at=? \
             WHERE item_id=? AND revision=? AND status=?",
            vec![to.into(), now().into(), item_id.into(), expected_revision.into(), from.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    if n != 1 {
        return Err(conflict());
    }
    audit(db, Audit { direction: "admin", event: if paused { "item_paused" } else { "item_resumed" }.into(), request_id: item_id.into(), decision: "ok".into(), ..Audit::default() }).await?;
    get_item(db, item_id).await
}

/// Moves a waiting item to `to_index` (0 = front) among the waiting items.
pub async fn move_item(
    db: &DatabaseConnection,
    item_id: &str,
    expected_revision: i64,
    to_index: usize,
) -> Result<Vec<Item>, HallError> {
    let tx = db.begin().await.map_err(storage)?;
    let item = get_item(&tx, item_id).await?;
    if item.revision != expected_revision || !["queued", "paused"].contains(&item.status.as_str()) {
        return Err(conflict());
    }
    let rows = tx
        .query_all(sql(
            "SELECT item_id FROM hall_cross_queue WHERE status IN ('queued','paused') ORDER BY position,created_at",
            vec![],
        ))
        .await
        .map_err(storage)?;
    let mut ids: Vec<String> = rows.iter().filter_map(|r| r.try_get("", "item_id").ok()).collect();
    ids.retain(|i| i != item_id);
    ids.insert(to_index.min(ids.len()), item_id.to_owned());
    // Positions of waiting items are renumbered from the smallest one they held.
    let base: i64 = tx
        .query_one(sql("SELECT COALESCE(MIN(position),1) AS p FROM hall_cross_queue WHERE status IN ('queued','paused')", vec![]))
        .await
        .map_err(storage)?
        .ok_or_else(|| storage("base"))?
        .try_get("", "p")
        .map_err(storage)?;
    for (n, id) in ids.iter().enumerate() {
        tx.execute(sql(
            "UPDATE hall_cross_queue SET position=? WHERE item_id=?",
            vec![(base + n as i64).into(), id.clone().into()],
        ))
        .await
        .map_err(storage)?;
    }
    tx.execute(sql(
        "UPDATE hall_cross_queue SET revision=revision+1,updated_at=? WHERE item_id=?",
        vec![now().into(), item_id.into()],
    ))
    .await
    .map_err(storage)?;
    audit(&tx, Audit { direction: "admin", event: "item_moved".into(), request_id: item_id.into(), decision: "ok".into(), reason: format!("to {to_index}"), ..Audit::default() }).await?;
    tx.commit().await.map_err(storage)?;
    list_items(db, true, 500).await
}

/// Ends an item for good. `from` lists the states it may leave.
pub async fn finish_item(
    db: &DatabaseConnection,
    item_id: &str,
    from: &[&str],
    status: &str,
    result: &str,
    result_files: &str,
) -> Result<bool, HallError> {
    let list = from.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(",");
    let t = now();
    let n = db
        .execute(sql(
            &format!(
                "UPDATE hall_cross_queue SET status=?,result=?,result_files=?,revision=revision+1,\
                 update_acked=0,updated_at=?,finished_at=? WHERE item_id=? AND status IN ({list})"
            ),
            vec![status.into(), result.into(), result_files.into(), t.clone().into(), t.into(), item_id.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    Ok(n == 1)
}

/// Takes a queued item for starting: it is `running` from now, before the
/// agent is launched (a launch can take a long time), so the sender is told the
/// truth and a stop in the meantime finds the item running. `false`: it was no
/// longer queued.
pub async fn claim_item(db: &DatabaseConnection, item_id: &str, member: &str) -> Result<bool, HallError> {
    let n = db
        .execute(sql(
            "UPDATE hall_cross_queue SET status='running',target_member=COALESCE(target_member,?),revision=revision+1,update_acked=0,updated_at=? \
             WHERE item_id=? AND status='queued' AND (SELECT COUNT(*) FROM hall_cross_queue WHERE status='running') < 5 AND (SELECT queue_paused FROM hall_cross_identity WHERE id=1)=0",
            vec![member.into(), now().into(), item_id.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    Ok(n == 1)
}

/// Records the task a claimed item runs as. `false`: the item was stopped
/// while it launched; the caller ends the task.
pub async fn attach_task(db: &DatabaseConnection, item_id: &str, task_id: &str) -> Result<bool, HallError> {
    let n = db
        .execute(sql(
            "UPDATE hall_cross_queue SET task_id=?,revision=revision+1,updated_at=? \
             WHERE item_id=? AND status='running' AND task_id IS NULL",
            vec![task_id.into(), now().into(), item_id.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    Ok(n == 1)
}

pub async fn set_reply(db: &DatabaseConnection, item_id: &str, text: &str, files_json: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_queue SET result=?,result_files=?,updated_at=? WHERE item_id=? AND status='running'",
        vec![text.into(), files_json.into(), now().into(), item_id.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// The sender confirmed the update with `status` (empty: any). A newer status
/// than the one acknowledged stays to be delivered.
pub async fn ack_update(db: &DatabaseConnection, origin_hall: &str, request_id: &str, status: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_queue SET update_acked=1 WHERE origin_hall=? AND request_id=? AND (?='' OR status=?)",
        vec![origin_hall.into(), request_id.into(), status.into(), status.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

pub async fn unacked_updates(db: &DatabaseConnection) -> Result<Vec<Item>, HallError> {
    Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE update_acked=0 AND status NOT IN ('queued','paused') ORDER BY updated_at LIMIT 50"),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Ready items in queue order. Claiming reserves one of the five receiver slots.
pub async fn startable(db: &DatabaseConnection, head: Option<&str>) -> Result<Vec<Item>, HallError> {
    let waiting = Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE status='queued' AND files_pending=0 AND NOT EXISTS (SELECT 1 FROM hall_xfer x WHERE x.direction='recv' AND x.kind='attachment' AND x.request_id=hall_cross_queue.request_id AND x.peer=hall_cross_queue.origin_hall AND x.status IN ('pending','active','failed','cancelled')) ORDER BY position,created_at"),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)?;
    Ok(waiting.into_iter().filter(|i| i.target_member.is_some() || head.is_some()).collect())
}

pub async fn running_items(db: &DatabaseConnection) -> Result<Vec<Item>, HallError> {
    Item::find_by_statement(sql(
        &format!("SELECT {ITEM_COLS} FROM hall_cross_queue WHERE status='running' ORDER BY position"),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

// ------------------------------------------------------------------ outbox

#[derive(Clone, Serialize, FromQueryResult, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Outbox {
    pub origin_session: Option<String>,
    pub request_id: String,
    pub origin_member: String,
    pub target_hall: String,
    pub target_member: Option<String>,
    pub mode: String,
    pub title: String,
    pub body: String,
    /// The blobs to send; large, so never part of a response.
    #[serde(skip_serializing)]
    pub files: String,
    pub hops: i64,
    pub parent_item: Option<String>,
    pub status: String,
    pub reason: String,
    pub result: String,
    pub result_files: String,
    pub cancel_requested: bool,
    /// Files this hall is still sending with the request.
    pub files_pending: i64,
    /// Result files still coming back.
    pub result_pending: i64,
    pub created_at: String,
    pub updated_at: String,
}
pub const OUTBOX_COLS: &str = "(SELECT session FROM hall_cross_dispatch_origin WHERE request_id=hall_cross_outbox.request_id) AS origin_session,request_id,origin_member,target_hall,target_member,mode,title,body,files,hops,\
    parent_item,status,reason,result,result_files,cancel_requested,files_pending,result_pending,created_at,updated_at";

pub async fn get_outbox(db: &DatabaseConnection, request_id: &str) -> Result<Option<Outbox>, HallError> {
    Outbox::find_by_statement(sql(
        &format!("SELECT {OUTBOX_COLS} FROM hall_cross_outbox WHERE request_id=?"),
        vec![request_id.into()],
    ))
    .one(db)
    .await
    .map_err(storage)
}

pub async fn insert_outbox(db: &DatabaseConnection, o: &Outbox) -> Result<(), HallError> {
    let txn = db.begin().await.map_err(storage)?;
    txn.execute(sql(
        "INSERT INTO hall_cross_outbox(request_id,origin_member,target_hall,target_member,mode,title,body,\
         files,hops,parent_item,status,reason,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            o.request_id.clone().into(),
            o.origin_member.clone().into(),
            o.target_hall.clone().into(),
            o.target_member.clone().into(),
            o.mode.clone().into(),
            o.title.clone().into(),
            o.body.clone().into(),
            o.files.clone().into(),
            o.hops.into(),
            o.parent_item.clone().into(),
            o.status.clone().into(),
            o.reason.clone().into(),
            o.created_at.clone().into(),
            o.updated_at.clone().into(),
        ],
    ))
    .await
    .map_err(storage)?;
    if let Some(session) = &o.origin_session {
        txn.execute(sql(
            "INSERT INTO hall_cross_dispatch_origin(request_id,session) VALUES(?,?)",
            vec![o.request_id.clone().into(), session.clone().into()],
        )).await.map_err(storage)?;
    }
    txn.commit().await.map_err(storage)
}

/// Moves the outbox row forward. A terminal row is never changed again, and a
/// late `queued` never overwrites `running` or later.
pub async fn update_outbox(
    db: &DatabaseConnection,
    request_id: &str,
    status: &str,
    reason: &str,
    result: Option<&str>,
    result_files: Option<&str>,
) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_outbox SET status=?, reason=?, result=COALESCE(?,result), \
         result_files=COALESCE(?,result_files), updated_at=? WHERE request_id=? \
         AND status NOT IN ('denied','done','failed','cancelled','stopped_by_sender','interrupted','timed_out','steered') \
         AND NOT (status='running' AND ?='queued')",
        vec![
            status.into(),
            reason.into(),
            result.map(str::to_owned).into(),
            result_files.map(str::to_owned).into(),
            now().into(),
            request_id.into(),
            status.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// Adds a note to a request's reason without changing its state (a result
/// file that did not arrive).
pub async fn set_outbox_note(db: &DatabaseConnection, request_id: &str, note: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_outbox SET reason=?,updated_at=? WHERE request_id=?",
        vec![note.into(), now().into(), request_id.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

pub async fn request_outbox_cancel(db: &DatabaseConnection, request_id: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_outbox SET cancel_requested=1,updated_at=? WHERE request_id=?",
        vec![now().into(), request_id.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

pub async fn pending_outbox(db: &DatabaseConnection) -> Result<Vec<Outbox>, HallError> {
    Outbox::find_by_statement(sql(
        &format!("SELECT {OUTBOX_COLS} FROM hall_cross_outbox WHERE status='sending' ORDER BY created_at LIMIT 50"),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn outbox_cancels(db: &DatabaseConnection) -> Result<Vec<Outbox>, HallError> {
    Outbox::find_by_statement(sql(
        &format!(
            "SELECT {OUTBOX_COLS} FROM hall_cross_outbox WHERE cancel_requested=1 AND status IN ('sending','queued','paused','running') LIMIT 50"
        ),
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn list_outbox(db: &DatabaseConnection, limit: i64) -> Result<Vec<Outbox>, HallError> {
    Outbox::find_by_statement(sql(
        &format!("SELECT {OUTBOX_COLS} FROM hall_cross_outbox ORDER BY created_at DESC LIMIT ?"),
        vec![limit.clamp(1, 500).into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Requests a head run sent on behalf of `parent_item`, still open.
pub async fn open_children(db: &DatabaseConnection, parent_item: &str) -> Result<Vec<Outbox>, HallError> {
    Outbox::find_by_statement(sql(
        &format!(
            "SELECT {OUTBOX_COLS} FROM hall_cross_outbox WHERE parent_item=? AND status IN ('sending','queued','paused','running')"
        ),
        vec![parent_item.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

// ------------------------------------------------------------ peer upkeep

/// Headquarters: forget a branch. Its grants stop working at once (revoked,
/// kept in the audit trail), and it can no longer authenticate.
pub async fn remove_peer(db: &DatabaseConnection, hall_id: &str) -> Result<String, HallError> {
    let row = db
        .query_one(sql("SELECT name FROM hall_cross_peer WHERE hall_id=?", vec![hall_id.into()]))
        .await
        .map_err(storage)?
        .ok_or_else(|| HallError::not_found("No such branch"))?;
    let name: String = row.try_get("", "name").map_err(storage)?;
    let t = now();
    db.execute(sql(
        "UPDATE hall_cross_grant SET enabled=0,revoked_at=?,revision=revision+1,updated_at=? WHERE hall_key=? AND enabled=1",
        vec![t.clone().into(), t.into(), hall_id.into()],
    ))
    .await
    .map_err(storage)?;
    db.execute(sql("DELETE FROM hall_cross_peer WHERE hall_id=?", vec![hall_id.into()])).await.map_err(storage)?;
    audit(db, Audit::admin("peer_removed", &name)).await?;
    Ok(name)
}

/// Headquarters: a new secret for a branch (the old one stops working). The
/// secret is returned once.
pub async fn rotate_peer_secret(db: &DatabaseConnection, hall_id: &str) -> Result<String, HallError> {
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let n = db
        .execute(sql(
            "UPDATE hall_cross_peer SET credential_hash=?,enabled=1 WHERE hall_id=?",
            vec![hash(&secret).into(), hall_id.into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    if n != 1 {
        return Err(HallError::not_found("No such branch"));
    }
    audit(db, Audit::admin("peer_secret_rotated", hall_id)).await?;
    Ok(secret)
}
