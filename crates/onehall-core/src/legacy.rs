//! Conversion of what 0.40.x allowed and the standalone no longer does, run
//! inside the import transaction (see `onehall_store::import::Converter`).
//!
//! - A `read_only` intake rule becomes `workspace` when every workspace
//!   member of the rule is a Codex member, and `all` otherwise (Claude has no
//!   workspace tier). The rule's revision goes up by one.
//! - A `restricted` member snapshot loses its `execution_mode` and frozen
//!   capabilities. Its digest changes, so the snapshot row and every task row
//!   that names it are rewritten together. The tier such a snapshot runs at
//!   comes from the intake rule, not the snapshot; the report line says which
//!   tier the member's engine maps to.
//!
//! Every change is one report line; nothing is changed silently.
use async_trait::async_trait;
use onehall_store::{
    import::{import_legacy_with, Converter, ImportReport},
    Database, StoreError,
};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbBackend, Statement};
use std::path::Path;

fn sql(q: &str, v: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, q, v)
}
fn fail(message: impl Into<String>) -> StoreError {
    StoreError::Import(message.into())
}

pub struct LegacyConversion;

/// The tier a 0.40.x member of `engine` gets when its restriction is dropped.
pub fn tier_for_engine(engine: &str) -> &'static str {
    if engine == "codex" {
        "workspace"
    } else {
        "all"
    }
}

#[async_trait]
impl Converter for LegacyConversion {
    async fn convert(&self, txn: &DatabaseTransaction) -> Result<Vec<String>, StoreError> {
        let mut lines = Vec::new();
        convert_rules(txn, &mut lines).await?;
        convert_snapshots(txn, &mut lines).await?;
        Ok(lines)
    }
}

async fn convert_rules(txn: &DatabaseTransaction, lines: &mut Vec<String>) -> Result<(), StoreError> {
    let rows = txn
        .query_all(sql(
            "SELECT g.grant_id AS grant_id, g.issuer_id AS issuer_id, \
             (SELECT group_concat(DISTINCT m.engine) FROM hall_branch_grant_workspace w \
              JOIN hall_member m ON m.member_id=w.member_id WHERE w.grant_id=g.grant_id) AS engines \
             FROM hall_branch_grant g WHERE g.tier='read_only' ORDER BY g.grant_id",
            vec![],
        ))
        .await?;
    for row in rows {
        let grant: String = row.try_get("", "grant_id")?;
        let issuer: String = row.try_get("", "issuer_id")?;
        let engines: Option<String> = row.try_get("", "engines")?;
        let engines = engines.unwrap_or_default();
        let list: Vec<&str> = engines.split(',').filter(|e| !e.is_empty()).collect();
        let tier = if list.iter().all(|e| *e == "codex") {
            "workspace"
        } else {
            "all"
        };
        txn.execute(sql(
            "UPDATE hall_branch_grant SET tier=?, revision=revision+1, updated_at=? WHERE grant_id=?",
            vec![tier.into(), chrono::Utc::now().to_rfc3339().into(), grant.clone().into()],
        ))
        .await?;
        lines.push(format!(
            "intake rule {grant} (sender {issuer}): read_only -> {tier} (workspace engines: {})",
            if list.is_empty() { "none".to_owned() } else { list.join(",") }
        ));
    }
    Ok(())
}

async fn convert_snapshots(
    txn: &DatabaseTransaction,
    lines: &mut Vec<String>,
) -> Result<(), StoreError> {
    let rows = txn
        .query_all(sql(
            "SELECT s.snapshot_id AS snapshot_id, s.member_id AS member_id, \
             s.snapshot_version AS snapshot_version, s.payload AS payload, \
             (SELECT engine FROM hall_member m WHERE m.member_id=s.member_id) AS engine \
             FROM hall_execution_snapshot s ORDER BY s.snapshot_id",
            vec![],
        ))
        .await?;
    // Every table that names a snapshot by (id, version).
    let tables: Vec<String> = txn
        .query_all(sql(
            "SELECT DISTINCT m.name AS name FROM sqlite_master m, pragma_table_info(m.name) a, \
             pragma_table_info(m.name) b WHERE m.type='table' AND a.name='snapshot_id' \
             AND b.name='snapshot_version' AND m.name NOT LIKE 'sqlite_%'",
            vec![],
        ))
        .await?
        .iter()
        .map(|r| r.try_get::<String>("", "name"))
        .collect::<Result<_, _>>()?;
    for row in rows {
        let id: String = row.try_get("", "snapshot_id")?;
        let member: String = row.try_get("", "member_id")?;
        let old_version: String = row.try_get("", "snapshot_version")?;
        let payload: String = row.try_get("", "payload")?;
        let engine: Option<String> = row.try_get("", "engine")?;
        let engine = engine.unwrap_or_default();
        let converted = match crate::members::convert_restricted_snapshot(&payload) {
            Ok(None) => continue,
            Ok(Some(c)) => c,
            Err(_) => {
                lines.push(format!(
                    "snapshot {id} (member {member}): restricted, could not be converted; \
                     it stays as it was and cannot start. Save a new snapshot"
                ));
                continue;
            }
        };
        let (new_payload, new_version) = converted;
        let clash = txn
            .query_one(sql(
                "SELECT 1 FROM hall_execution_snapshot WHERE member_id=? AND snapshot_version=?",
                vec![member.clone().into(), new_version.clone().into()],
            ))
            .await?;
        if clash.is_some() {
            lines.push(format!(
                "snapshot {id} (member {member}): restricted, an identical converted snapshot \
                 already exists; left as it was"
            ));
            continue;
        }
        let mut changed = 0u64;
        for table in &tables {
            if table == "hall_execution_snapshot" {
                continue;
            }
            changed += txn
                .execute(sql(
                    &format!(
                        "UPDATE \"{table}\" SET snapshot_version=? WHERE snapshot_id=? AND snapshot_version=?"
                    ),
                    vec![new_version.clone().into(), id.clone().into(), old_version.clone().into()],
                ))
                .await?
                .rows_affected();
        }
        let n = txn
            .execute(sql(
                "UPDATE hall_execution_snapshot SET payload=?, snapshot_version=? \
                 WHERE snapshot_id=? AND snapshot_version=?",
                vec![new_payload.into(), new_version.into(), id.clone().into(), old_version.into()],
            ))
            .await?
            .rows_affected();
        if n != 1 {
            return Err(fail(format!("snapshot {id} changed while it was converted")));
        }
        lines.push(format!(
            "snapshot {id} (member {member}, engine {engine}): restricted removed; runs at tier {} \
             ({changed} task rows followed the new digest)",
            tier_for_engine(&engine)
        ));
    }
    Ok(())
}

/// Import a 0.40.x database with the conversions above.
pub async fn import(legacy: &Path, target: &Database) -> Result<ImportReport, StoreError> {
    import_legacy_with(legacy, target, Some(&LegacyConversion)).await
}

#[cfg(test)]
#[path = "legacy_tests.rs"]
mod tests;
