//! Standing intake rules ("接单规则"): the branch owner decides once which
//! workspaces a trusted sender may use and at which permission tier. A worker
//! accepts matching intakes with the member's current snapshot and runs the
//! existing review → approve → dispatch steps; anything outside the rule is
//! refused with a reason. Never mounted on the network; rules are edited only
//! through the local desktop path.
use super::{binding, inbox};
use crate::{app_error::AppCommandError, hall::tasks};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, FromQueryResult, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

const MAX_RULES_BYTES: usize = 16 * 1024;
const TICK: Duration = Duration::from_secs(3);
/// What the 0.39 dispatch panel sends when the sender leaves the choice to the branch.
const UNSPECIFIED: [&str; 2] = ["", "worker"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    ReadOnly,
    Workspace,
    All,
}
impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Workspace => "workspace",
            Self::All => "all",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Workspace {
    pub member_id: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Save {
    pub issuer_id: String,
    /// 0 creates the rule; otherwise the revision the editor saw.
    pub expected_revision: i64,
    pub tier: Tier,
    pub auto_start: bool,
    pub rules: String,
    pub max_running: i64,
    pub enabled: bool,
    /// Whether the sender may read the owner's own sessions in these
    /// workspaces. Left as it was when absent.
    #[serde(default)]
    pub read_owner_sessions: Option<bool>,
    pub workspaces: Vec<Workspace>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub grant_id: String,
    pub issuer_id: String,
    pub issuer_name: String,
    pub tier: Tier,
    pub auto_start: bool,
    pub rules: String,
    pub max_running: i64,
    pub enabled: bool,
    pub revision: i64,
    pub read_owner_sessions: bool,
    pub workspaces: Vec<Workspace>,
}

#[derive(Serialize, FromQueryResult, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub issuer_id: String,
    pub dispatch_id: String,
    pub title: String,
    pub grant_revision: i64,
    pub tier: String,
    pub task_id: Option<String>,
    pub state: String,
    pub reason: String,
    pub updated_at: String,
}

fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Intake rules are unavailable")
}
fn invalid(message: &str) -> AppCommandError {
    AppCommandError::invalid_input(message.to_owned())
}
fn sql(query: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}
fn uuid(raw: &str) -> Result<String, AppCommandError> {
    uuid::Uuid::parse_str(raw)
        .map(|v| v.to_string())
        .map_err(|_| invalid("Invalid identity"))
}
fn workspace_name_valid(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(FromQueryResult)]
struct GrantRow {
    grant_id: String,
    issuer_id: String,
    issuer_name: String,
    tier: String,
    auto_start: bool,
    rules: String,
    max_running: i64,
    enabled: bool,
    revision: i64,
    read_owner_sessions: bool,
}
fn tier_of(raw: &str) -> Result<Tier, AppCommandError> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(storage)
}

async fn workspaces<C: ConnectionTrait>(
    db: &C,
    grant: &str,
) -> Result<Vec<Workspace>, AppCommandError> {
    #[derive(FromQueryResult)]
    struct W {
        member_id: String,
        name: String,
    }
    Ok(W::find_by_statement(sql(
        "SELECT member_id,name FROM hall_branch_grant_workspace WHERE grant_id=? ORDER BY name",
        vec![grant.into()],
    ))
    .all(db)
    .await
    .map_err(storage)?
    .into_iter()
    .map(|w| Workspace {
        member_id: w.member_id,
        name: w.name,
    })
    .collect())
}

pub async fn list(db: &DatabaseConnection) -> Result<Vec<Grant>, AppCommandError> {
    let rows = GrantRow::find_by_statement(sql(
        "SELECT g.grant_id,g.issuer_id,t.name AS issuer_name,g.tier,g.auto_start,g.rules,\
         g.max_running,g.enabled,g.revision,g.read_owner_sessions FROM hall_branch_grant g \
         JOIN hall_branch_trust t ON t.issuer_id=g.issuer_id ORDER BY t.name,g.grant_id",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(Grant {
            workspaces: workspaces(db, &r.grant_id).await?,
            tier: tier_of(&r.tier)?,
            grant_id: r.grant_id,
            issuer_id: r.issuer_id,
            issuer_name: r.issuer_name,
            auto_start: r.auto_start,
            rules: r.rules,
            max_running: r.max_running,
            enabled: r.enabled,
            revision: r.revision,
            read_owner_sessions: r.read_owner_sessions,
        })
    }
    Ok(out)
}

pub async fn runs(db: &DatabaseConnection) -> Result<Vec<Run>, AppCommandError> {
    Run::find_by_statement(sql(
        "SELECT r.issuer_id,r.dispatch_id,i.title,r.grant_revision,r.tier,r.task_id,r.state,\
         r.reason,r.updated_at FROM hall_branch_grant_run r JOIN hall_branch_inbox i \
         ON i.issuer_id=r.issuer_id AND i.dispatch_id=r.dispatch_id \
         ORDER BY r.updated_at DESC LIMIT 200",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Creates or replaces the sender's rule. Changes apply to intakes the worker
/// has not looked at yet; work already started keeps the tier it started with.
pub async fn save(db: &DatabaseConnection, s: Save) -> Result<Grant, AppCommandError> {
    let issuer = uuid(&s.issuer_id)?;
    if s.rules.len() > MAX_RULES_BYTES {
        return Err(invalid("Rules are too long"));
    }
    if !(1..=8).contains(&s.max_running) || s.expected_revision < 0 {
        return Err(invalid("Invalid intake rule"));
    }
    let mut seen_members = std::collections::BTreeSet::new();
    let mut seen_names = std::collections::BTreeSet::new();
    let mut list = Vec::with_capacity(s.workspaces.len());
    for w in s.workspaces {
        let member = uuid(&w.member_id)?;
        if !workspace_name_valid(&w.name) {
            return Err(invalid(
                "Workspace names use letters, digits, '.', '_' or '-' (at most 64)",
            ));
        }
        if !seen_members.insert(member.clone()) || !seen_names.insert(w.name.clone()) {
            return Err(invalid("Each workspace and name may appear once"));
        }
        list.push(Workspace {
            member_id: member,
            name: w.name,
        });
    }
    let tx = db.begin().await.map_err(storage)?;
    // First write takes the lock; a revoked sender cannot gain a rule.
    let trusted = tx
        .execute(sql(
            "UPDATE hall_branch_trust SET revision=revision WHERE issuer_id=? AND enabled=1",
            vec![issuer.clone().into()],
        ))
        .await
        .map_err(storage)?;
    if trusted.rows_affected() != 1 {
        return Err(AppCommandError::permission_denied(
            "Only an enabled headquarters can receive an intake rule",
        ));
    }
    for w in &list {
        if tx
            .query_one(sql(
                "SELECT 1 FROM hall_member WHERE member_id=?",
                vec![w.member_id.clone().into()],
            ))
            .await
            .map_err(storage)?
            .is_none()
        {
            return Err(AppCommandError::not_found("Workspace member not found"));
        }
    }
    let at = now();
    let existing = tx
        .query_one(sql(
            "SELECT grant_id,revision FROM hall_branch_grant WHERE issuer_id=?",
            vec![issuer.clone().into()],
        ))
        .await
        .map_err(storage)?;
    let grant_id = match existing {
        None if s.expected_revision == 0 => {
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(sql(
                "INSERT INTO hall_branch_grant(grant_id,issuer_id,tier,auto_start,rules,max_running,\
                 enabled,read_owner_sessions,revision,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,1,?,?)",
                vec![
                    id.clone().into(),
                    issuer.clone().into(),
                    s.tier.as_str().into(),
                    s.auto_start.into(),
                    s.rules.into(),
                    s.max_running.into(),
                    s.enabled.into(),
                    s.read_owner_sessions.unwrap_or(false).into(),
                    at.clone().into(),
                    at.into(),
                ],
            ))
            .await
            .map_err(storage)?;
            id
        }
        Some(row) => {
            let id: String = row.try_get("", "grant_id").map_err(storage)?;
            let changed = tx
                .execute(sql(
                    "UPDATE hall_branch_grant SET tier=?,auto_start=?,rules=?,max_running=?,enabled=?,\
                     read_owner_sessions=COALESCE(?,read_owner_sessions),\
                     revision=revision+1,updated_at=? WHERE grant_id=? AND revision=?",
                    vec![
                        s.tier.as_str().into(),
                        s.auto_start.into(),
                        s.rules.into(),
                        s.max_running.into(),
                        s.enabled.into(),
                        s.read_owner_sessions.into(),
                        at.into(),
                        id.clone().into(),
                        s.expected_revision.into(),
                    ],
                ))
                .await
                .map_err(storage)?;
            if changed.rows_affected() != 1 {
                return Err(AppCommandError::already_exists(
                    "Intake rule changed; refresh before saving",
                ));
            }
            tx.execute(sql(
                "DELETE FROM hall_branch_grant_workspace WHERE grant_id=?",
                vec![id.clone().into()],
            ))
            .await
            .map_err(storage)?;
            id
        }
        None => {
            return Err(AppCommandError::already_exists(
                "Intake rule changed; refresh before saving",
            ))
        }
    };
    for w in &list {
        tx.execute(sql(
            "INSERT INTO hall_branch_grant_workspace(grant_id,member_id,name) VALUES(?,?,?)",
            vec![
                grant_id.clone().into(),
                w.member_id.clone().into(),
                w.name.clone().into(),
            ],
        ))
        .await
        .map_err(storage)?;
    }
    tx.commit().await.map_err(storage)?;
    list_one(db, &grant_id).await
}

async fn list_one(db: &DatabaseConnection, grant: &str) -> Result<Grant, AppCommandError> {
    list(db)
        .await?
        .into_iter()
        .find(|g| g.grant_id == grant)
        .ok_or_else(|| storage("missing"))
}

/// The owner's current rules text for work an intake rule started, read at
/// launch so an edit applies to the next run without a new approval.
pub async fn rules_for_task(
    db: &DatabaseConnection,
    task_id: &str,
) -> Result<Option<String>, AppCommandError> {
    let row = db
        .query_one(sql(
            "SELECT g.rules FROM hall_branch_grant_run r \
             JOIN hall_branch_grant g ON g.grant_id = r.grant_id \
             WHERE r.task_id = ?",
            vec![task_id.into()],
        ))
        .await
        .map_err(storage)?;
    let rules = match row {
        Some(r) => r.try_get::<String>("", "rules").map_err(storage)?,
        None => return Ok(None),
    };
    let rules = rules.trim();
    Ok((!rules.is_empty()).then(|| rules.to_owned()))
}

/// Puts the owner's rules ahead of the task so the agent reads them first.
pub fn with_rules(rules: Option<&str>, prompt: String) -> String {
    match rules {
        Some(r) => format!("Rules from this computer's owner:\n{r}\n\n{prompt}"),
        None => prompt,
    }
}

/// A sender withdrew work the rule has not started. The worker only starts
/// `approved` rows, so marking it failed is what keeps it from starting later.
pub(super) async fn stop_unstarted(
    db: &DatabaseConnection,
    issuer: &str,
    dispatch: &str,
) -> Result<bool, AppCommandError> {
    let changed = db
        .execute(sql(
            "UPDATE hall_branch_grant_run SET state='failed',reason='Stopped by the sender',\
             updated_at=? WHERE issuer_id=? AND dispatch_id=? \
             AND state IN ('accepted','approved','manual')",
            vec![now().into(), issuer.into(), dispatch.into()],
        ))
        .await
        .map_err(storage)?;
    Ok(changed.rows_affected() == 1)
}

/// Starts approved work. The team controller implements this; tests use a fake.
#[async_trait::async_trait]
pub trait Starter: Send + Sync {
    async fn start(&self, task_id: String, queued_revision: i64) -> Result<(), AppCommandError>;
}

#[async_trait::async_trait]
impl Starter for crate::hall::tasks::runtime::control::Controller {
    async fn start(&self, task_id: String, queued_revision: i64) -> Result<(), AppCommandError> {
        self.dispatch(task_id, queued_revision).await.map(|_| ())
    }
}

pub fn spawn_worker(db: DatabaseConnection, starter: Arc<dyn Starter>) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = tick(&db, starter.as_ref()).await {
                tracing::warn!("[hall] intake rule worker: {}", e.message);
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

/// One pass: look at new intakes, then move accepted work forward.
pub async fn tick(db: &DatabaseConnection, starter: &dyn Starter) -> Result<(), AppCommandError> {
    intake(db).await?;
    advance(db, starter).await
}

#[derive(FromQueryResult)]
struct Pending {
    issuer_id: String,
    dispatch_id: String,
    member_ref: String,
    revision: i64,
    grant_id: String,
    grant_revision: i64,
    tier: String,
}

async fn record<C: ConnectionTrait>(
    db: &C,
    p: &Pending,
    task: Option<&str>,
    state: &str,
    reason: &str,
) -> Result<(), AppCommandError> {
    let at = now();
    db.execute(sql(
        "INSERT INTO hall_branch_grant_run(issuer_id,dispatch_id,grant_id,grant_revision,tier,task_id,\
         state,reason,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(issuer_id,dispatch_id) DO NOTHING",
        vec![
            p.issuer_id.clone().into(),
            p.dispatch_id.clone().into(),
            p.grant_id.clone().into(),
            p.grant_revision.into(),
            p.tier.clone().into(),
            task.map(str::to_owned).into(),
            state.into(),
            reason.into(),
            at.clone().into(),
            at.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

enum Choice {
    Member(String),
    Manual(&'static str),
    Refuse(&'static str),
}

/// Whether the intake rule will start work just filed from `issuer` on its
/// own, so the sender is not told it waits for a person.
pub(super) async fn starts_on_its_own(
    db: &DatabaseConnection,
    issuer: &str,
    member_ref: &str,
) -> Result<bool, AppCommandError> {
    let grant = db
        .query_one(sql(
            "SELECT g.grant_id FROM hall_branch_grant g \
             JOIN hall_branch_trust t ON t.issuer_id=g.issuer_id AND t.enabled=1 \
             WHERE g.issuer_id=? AND g.enabled=1 AND g.auto_start=1",
            vec![issuer.into()],
        ))
        .await
        .map_err(storage)?;
    let Some(grant) = grant else {
        return Ok(false);
    };
    let grant: String = grant.try_get("", "grant_id").map_err(storage)?;
    Ok(matches!(
        choose(db, &grant, member_ref).await?,
        Choice::Member(_)
    ))
}

async fn choose(
    db: &DatabaseConnection,
    grant_id: &str,
    member_ref: &str,
) -> Result<Choice, AppCommandError> {
    let list = workspaces(db, grant_id).await?;
    let wanted = member_ref.trim();
    let hit = if UNSPECIFIED.contains(&wanted) {
        match list.as_slice() {
            [only] => Some(only),
            [] => return Ok(Choice::Refuse("The intake rule opens no workspace")),
            _ => return Ok(Choice::Manual("No workspace named; choose one by hand")),
        }
    } else {
        list.iter()
            .find(|w| w.member_id == wanted || w.name == wanted)
    };
    Ok(match hit {
        Some(w) => Choice::Member(w.member_id.clone()),
        None => Choice::Refuse("The requested workspace is not in the intake rule"),
    })
}

async fn current_snapshot(
    db: &DatabaseConnection,
    member: &str,
) -> Result<Result<String, &'static str>, AppCommandError> {
    let row = db
        .query_one(sql(
            "SELECT m.enabled AS enabled,(SELECT s.snapshot_id FROM hall_execution_snapshot s \
             WHERE s.member_id=m.member_id AND s.member_revision=m.revision \
             ORDER BY s.created_at DESC,s.snapshot_id LIMIT 1) AS snapshot_id \
             FROM hall_member m WHERE m.member_id=?",
            vec![member.into()],
        ))
        .await
        .map_err(storage)?;
    let Some(row) = row else {
        return Ok(Err("The workspace member no longer exists"));
    };
    if !row.try_get::<bool>("", "enabled").map_err(storage)? {
        return Ok(Err("The workspace member is switched off"));
    }
    if let Some(id) = row
        .try_get::<Option<String>>("", "snapshot_id")
        .map_err(storage)?
    {
        return Ok(Ok(id));
    }
    // No snapshot for the member's current revision: freeze one through the
    // same checks the freeze button runs.
    let frozen = crate::hall::members::freeze_current(db, member).await;
    Ok(match frozen {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err("The workspace configuration does not pass its checks"),
        Err(_) => Err("The workspace configuration could not be frozen"),
    })
}

async fn intake(db: &DatabaseConnection) -> Result<(), AppCommandError> {
    let pending = Pending::find_by_statement(sql(
        "SELECT i.issuer_id,i.dispatch_id,i.member_ref,i.revision,g.grant_id,\
         g.revision AS grant_revision,g.tier FROM hall_branch_inbox i \
         JOIN hall_branch_grant g ON g.issuer_id=i.issuer_id AND g.enabled=1 AND g.auto_start=1 \
         JOIN hall_branch_trust t ON t.issuer_id=i.issuer_id AND t.enabled=1 \
         WHERE i.status='awaiting_confirmation' AND NOT EXISTS (SELECT 1 FROM hall_branch_grant_run r \
         WHERE r.issuer_id=i.issuer_id AND r.dispatch_id=i.dispatch_id) \
         ORDER BY i.created_at,i.dispatch_id LIMIT 16",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)?;
    for p in pending {
        let member = match choose(db, &p.grant_id, &p.member_ref).await? {
            Choice::Member(m) => m,
            Choice::Manual(reason) => {
                record(db, &p, None, "manual", reason).await?;
                continue;
            }
            Choice::Refuse(reason) => {
                refuse(db, &p, reason).await?;
                continue;
            }
        };
        let snapshot = match current_snapshot(db, &member).await? {
            Ok(s) => s,
            Err(reason) => {
                refuse(db, &p, reason).await?;
                continue;
            }
        };
        let accepted = binding::accept_local(
            db,
            binding::Request {
                issuer_id: p.issuer_id.clone(),
                dispatch_id: p.dispatch_id.clone(),
                expected_revision: p.revision,
                member_id: member,
                snapshot_id: snapshot,
                project_id: None,
            },
        )
        .await;
        match accepted {
            Ok(b) => record(db, &p, Some(&b.task_id), "accepted", "").await?,
            // Someone decided by hand in the meantime; leave that decision alone.
            Err(_) if decided(db, &p).await? => {}
            Err(e) => record(db, &p, None, "failed", &e.message).await?,
        }
    }
    Ok(())
}

async fn decided(db: &DatabaseConnection, p: &Pending) -> Result<bool, AppCommandError> {
    Ok(inbox::get(db, &p.issuer_id, &p.dispatch_id)
        .await?
        .receipt
        .status
        != "awaiting_confirmation")
}

async fn refuse(db: &DatabaseConnection, p: &Pending, reason: &str) -> Result<(), AppCommandError> {
    let tx = db.begin().await.map_err(storage)?;
    match inbox::decide(
        &tx,
        &p.issuer_id,
        &p.dispatch_id,
        p.revision,
        inbox::Decision::Reject,
    )
    .await
    {
        Ok(_) => {
            record(&tx, p, None, "rejected", reason).await?;
            tx.commit().await.map_err(storage)?;
        }
        // A person decided first; theirs stands and nothing is recorded.
        Err(_) => tx.rollback().await.map_err(storage)?,
    }
    Ok(())
}

#[derive(FromQueryResult)]
struct Accepted {
    dispatch_id: String,
    grant_id: String,
    task_id: String,
    state: String,
    queued_revision: Option<i64>,
    max_running: i64,
    grant_live: bool,
}

/// The submission id of the rule's approval, stable per dispatch so a retried
/// pass finds the approval it already made.
fn approval_submission(dispatch: &str) -> String {
    let digest = Sha256::digest(format!("onehall-grant-approval:{dispatch}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

async fn running(db: &DatabaseConnection, grant: &str) -> Result<i64, AppCommandError> {
    db.query_one(sql(
        "SELECT COUNT(*) AS n FROM hall_branch_grant_run r JOIN hall_task t ON t.task_id=r.task_id \
         WHERE r.grant_id=? AND r.state='started' AND t.status IN ('running','awaiting_permission')",
        vec![grant.into()],
    ))
    .await
    .map_err(storage)?
    .ok_or_else(|| storage("missing"))?
    .try_get("", "n")
    .map_err(storage)
}

async fn set_state(
    db: &DatabaseConnection,
    dispatch: &str,
    state: &str,
    queued_revision: Option<i64>,
    reason: &str,
) -> Result<(), AppCommandError> {
    db.execute(sql(
        "UPDATE hall_branch_grant_run SET state=?,queued_revision=COALESCE(?,queued_revision),\
         reason=?,updated_at=? WHERE dispatch_id=?",
        vec![
            state.into(),
            queued_revision.into(),
            reason.into(),
            now().into(),
            dispatch.into(),
        ],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

async fn advance(db: &DatabaseConnection, starter: &dyn Starter) -> Result<(), AppCommandError> {
    let rows = Accepted::find_by_statement(sql(
        "SELECT r.dispatch_id,r.grant_id,r.task_id,r.state,r.queued_revision,g.max_running,\
         (g.enabled=1 AND t.enabled=1) AS grant_live FROM hall_branch_grant_run r \
         JOIN hall_branch_grant g ON g.grant_id=r.grant_id \
         JOIN hall_branch_trust t ON t.issuer_id=r.issuer_id \
         WHERE r.state IN ('accepted','approved') AND r.task_id IS NOT NULL \
         ORDER BY r.created_at,r.dispatch_id LIMIT 16",
        vec![],
    ))
    .all(db)
    .await
    .map_err(storage)?;
    for r in rows {
        if !r.grant_live {
            // The draft stays for a person to review; the rule no longer covers it.
            set_state(db, &r.dispatch_id, "manual", None, "The intake rule was switched off")
                .await?;
            continue;
        }
        let status = tasks::get_task(db, r.task_id.clone()).await?.task.status;
        let queued = match (r.state.as_str(), status.as_str(), r.queued_revision) {
            ("accepted", "draft", _) => {
                let plan = match tasks::review::preview(db, &r.task_id).await {
                    Ok(plan) => plan,
                    // Input files still uploading: try again next pass.
                    Err(_) => continue,
                };
                let receipt = tasks::review::approve(
                    db,
                    tasks::review::Approval {
                        task_id: r.task_id.clone(),
                        expected_revision: plan.task_revision,
                        plan_hash: plan.plan_hash,
                        submission_id: approval_submission(&r.dispatch_id),
                    },
                )
                .await;
                match receipt {
                    Ok(q) => {
                        set_state(db, &r.dispatch_id, "approved", Some(q.task_revision), "")
                            .await?;
                        q.task_revision
                    }
                    Err(e) => {
                        set_state(db, &r.dispatch_id, "failed", None, &e.message).await?;
                        continue;
                    }
                }
            }
            ("approved", "queued", Some(revision)) => revision,
            // From here on a person acted on the task by hand; their decision stands.
            ("accepted", "queued", _) => {
                set_state(db, &r.dispatch_id, "manual", None, "Approved by hand").await?;
                continue;
            }
            (_, "draft" | "cancelled", _) => {
                set_state(db, &r.dispatch_id, "failed", None, "The task was changed by hand")
                    .await?;
                continue;
            }
            _ => {
                set_state(db, &r.dispatch_id, "started", None, "").await?;
                continue;
            }
        };
        if running(db, &r.grant_id).await? >= r.max_running {
            continue;
        }
        match starter.start(r.task_id.clone(), queued).await {
            Ok(()) => set_state(db, &r.dispatch_id, "started", None, "").await?,
            // Busy member, closed transport or a full team: stay approved and retry.
            Err(e) => {
                tracing::debug!("[hall] intake rule start deferred: {}", e.message);
            }
        }
    }
    Ok(())
}
