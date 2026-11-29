//! One-way, read-only import of a OneHall 0.40.x (Codeg branch) database.
//!
//! The legacy file is opened `mode=ro` with `query_only` on, so nothing in it
//! can change. Copied: every `hall_*` table, plus the Codeg host tables hall
//! rows point at (`folder`, `assistant`, `remote_workspace_connection`) with
//! their ids kept, so every reference stays valid. Codeg-only columns of the
//! host tables (`assistant.avatar`, `folder.color`, ...) are left behind and
//! listed in the report. Codeg's other tables (conversations, settings,
//! `app_metadata`) are not copied.
//!
//! The target must be a fresh OneHall database: no row in any copied table
//! (the two singleton rows a fresh schema seeds are replaced).
//! Everything is one transaction with foreign keys checked at commit; the
//! row count of every table is compared before committing, so the import
//! either lands whole and verified or not at all.
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database as SeaDatabase, DatabaseConnection, DbBackend,
    DatabaseTransaction, Statement, TransactionTrait, Value,
};
use serde::Serialize;

use crate::{sqlite_url, Database, StoreError};

/// The last hall migration 0.40.1 shipped. An older database must first be
/// opened once by OneHall 0.40.1, which upgrades it.
pub const REQUIRED_LEGACY_MIGRATION: &str = "onehall_m20261119_000004_grant_read_owner";

/// Codeg tables hall rows refer to; copied with Codeg-only columns dropped.
pub const HOST_TABLES: [&str; 3] = ["folder", "assistant", "remote_workspace_connection"];

/// Tables a fresh database already seeds with one row, and the condition a
/// row must meet to still be that seed. They are replaced by the import.
const SEEDED: [(&str, &str); 2] = [
    ("hall_peer_setting", "id=1 AND enabled=0"),
    ("hall_role_binding", "member_id IS NULL AND revision=1"),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableCount {
    pub table: String,
    pub legacy_rows: i64,
    pub imported_rows: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub tables: Vec<TableCount>,
    /// `table.column` present in the legacy file but not kept.
    pub dropped_columns: Vec<String>,
    /// One line per row a [`Converter`] changed or left alone on purpose.
    pub conversions: Vec<String>,
}

/// A step that runs inside the import transaction after every table is
/// copied and counted, before the foreign-key check. Returns report lines.
/// An `Err` rolls the whole import back.
#[async_trait::async_trait]
pub trait Converter: Send + Sync {
    async fn convert(&self, txn: &DatabaseTransaction) -> Result<Vec<String>, StoreError>;
}

fn import_error(message: impl Into<String>) -> StoreError {
    StoreError::Import(message.into())
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn stmt(sql: impl Into<String>) -> Statement {
    Statement::from_string(DbBackend::Sqlite, sql.into())
}

/// Opens `path` read-only. Fails if it does not exist (never creates one).
pub async fn open_legacy(path: &Path) -> Result<DatabaseConnection, StoreError> {
    if !path.is_file() {
        return Err(import_error(format!(
            "Legacy database {} does not exist",
            path.display()
        )));
    }
    let mut opts = ConnectOptions::new(sqlite_url(path, "ro"));
    opts.max_connections(1)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(10))
        .sqlx_logging(false);
    let conn = SeaDatabase::connect(opts).await?;
    conn.execute(stmt("PRAGMA query_only=ON;")).await?;
    Ok(conn)
}

async fn tables<C: ConnectionTrait>(conn: &C) -> Result<BTreeSet<String>, StoreError> {
    let rows = conn
        .query_all(stmt(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        ))
        .await?;
    rows.iter()
        .map(|r| r.try_get::<String>("", "name").map_err(StoreError::from))
        .collect()
}

async fn columns<C: ConnectionTrait>(conn: &C, table: &str) -> Result<Vec<String>, StoreError> {
    let rows = conn
        .query_all(stmt(format!("SELECT name FROM pragma_table_info({})", {
            format!("'{}'", table.replace('\'', "''"))
        })))
        .await?;
    rows.iter()
        .map(|r| r.try_get::<String>("", "name").map_err(StoreError::from))
        .collect()
}

async fn count<C: ConnectionTrait>(conn: &C, table: &str) -> Result<i64, StoreError> {
    let row = conn
        .query_one(stmt(format!("SELECT COUNT(*) AS n FROM {}", quote(table))))
        .await?
        .ok_or_else(|| import_error("COUNT returned no row"))?;
    Ok(row.try_get::<i64>("", "n")?)
}

fn to_value(json: serde_json::Value) -> Result<Value, StoreError> {
    Ok(match json {
        serde_json::Value::Null => Value::String(None),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::BigInt(Some(i)),
            None => Value::Double(n.as_f64()),
        },
        serde_json::Value::String(s) => Value::String(Some(Box::new(s))),
        other => return Err(import_error(format!("Unexpected cell value {other}"))),
    })
}

/// Copies the legacy hall data at `legacy` into `target`. Reads `legacy`
/// only. See the module docs for what is copied and the guarantees.
pub async fn import_legacy(legacy: &Path, target: &Database) -> Result<ImportReport, StoreError> {
    import_legacy_with(legacy, target, None).await
}

/// As [`import_legacy`], with a [`Converter`] inside the transaction.
pub async fn import_legacy_with(
    legacy: &Path,
    target: &Database,
    converter: Option<&dyn Converter>,
) -> Result<ImportReport, StoreError> {
    let source = open_legacy(legacy).await?;
    let result = import_from(&source, target, converter).await;
    source.close().await?;
    result
}

async fn import_from(
    source: &DatabaseConnection,
    target: &Database,
    converter: Option<&dyn Converter>,
) -> Result<ImportReport, StoreError> {
    let legacy_tables = tables(source).await?;
    if !legacy_tables.contains("seaql_migrations")
        || source
            .query_one(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT 1 FROM seaql_migrations WHERE version=?",
                [REQUIRED_LEGACY_MIGRATION.into()],
            ))
            .await?
            .is_none()
    {
        return Err(import_error(format!(
            "Not a OneHall 0.40.1 database (missing migration {REQUIRED_LEGACY_MIGRATION}); \
             open it once with OneHall 0.40.1 first"
        )));
    }
    let target_tables = tables(&target.conn).await?;
    let mut plan: Vec<String> = HOST_TABLES.iter().map(|t| t.to_string()).collect();
    plan.extend(legacy_tables.iter().filter(|t| t.starts_with("hall_")).cloned());
    for table in &plan {
        if !legacy_tables.contains(table) {
            return Err(import_error(format!("Legacy database has no table {table}")));
        }
        if !target_tables.contains(table) {
            return Err(import_error(format!("This OneHall has no table {table}")));
        }
        let untouched = match SEEDED.iter().find(|(t, _)| t == table) {
            Some((_, seed)) => {
                let row = target
                    .conn
                    .query_one(stmt(format!(
                        "SELECT COUNT(*) AS n FROM {} WHERE NOT ({seed})",
                        quote(table)
                    )))
                    .await?
                    .ok_or_else(|| import_error("COUNT returned no row"))?;
                row.try_get::<i64>("", "n")? == 0
            }
            None => count(&target.conn, table).await? == 0,
        };
        if !untouched {
            return Err(StoreError::Conflict(format!(
                "Import needs an empty OneHall database; {table} already has rows"
            )));
        }
    }

    let mut dropped_columns = Vec::new();
    let mut copies = Vec::new();
    for table in &plan {
        let legacy_cols = columns(source, table).await?;
        let target_cols = columns(&target.conn, table).await?;
        let host = HOST_TABLES.contains(&table.as_str());
        for col in &legacy_cols {
            if !target_cols.contains(col) {
                if !host {
                    return Err(import_error(format!(
                        "Legacy column {table}.{col} has no place in this OneHall"
                    )));
                }
                dropped_columns.push(format!("{table}.{col}"));
            }
        }
        let common: Vec<String> = target_cols
            .into_iter()
            .filter(|c| legacy_cols.contains(c))
            .collect();
        let legacy_rows = count(source, table).await?;
        let select = format!(
            "SELECT json_array({}) AS row FROM {}",
            common.iter().map(|c| quote(c)).collect::<Vec<_>>().join(","),
            quote(table)
        );
        let rows = source.query_all(stmt(select)).await?;
        if rows.len() as i64 != legacy_rows {
            return Err(import_error(format!("{table} changed while it was read")));
        }
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            let raw: String = row.try_get("", "row")?;
            let cells: Vec<serde_json::Value> = serde_json::from_str(&raw)
                .map_err(|e| import_error(format!("{table}: unreadable row ({e})")))?;
            values.push(cells.into_iter().map(to_value).collect::<Result<Vec<_>, _>>()?);
        }
        copies.push((table.clone(), common, legacy_rows, values));
    }

    let txn = target.conn.begin().await?;
    // Rows go in table by table; references are checked once, at commit.
    txn.execute(stmt("PRAGMA defer_foreign_keys=ON;")).await?;
    for (table, _) in SEEDED {
        txn.execute(stmt(format!("DELETE FROM {}", quote(table)))).await?;
    }
    let mut report = Vec::new();
    for (table, common, legacy_rows, rows) in copies {
        let insert = format!(
            "INSERT INTO {}({}) VALUES({})",
            quote(&table),
            common.iter().map(|c| quote(c)).collect::<Vec<_>>().join(","),
            vec!["?"; common.len()].join(",")
        );
        for row in rows {
            txn.execute(Statement::from_sql_and_values(DbBackend::Sqlite, &insert, row))
                .await?;
        }
        let imported_rows = count(&txn, &table).await?;
        if imported_rows != legacy_rows {
            return Err(import_error(format!(
                "{table}: {legacy_rows} legacy rows but {imported_rows} imported"
            )));
        }
        report.push(TableCount {
            table,
            legacy_rows,
            imported_rows,
        });
    }
    let conversions = match converter {
        Some(c) => c.convert(&txn).await?,
        None => Vec::new(),
    };
    let violations = txn.query_all(stmt("PRAGMA foreign_key_check;")).await?;
    if !violations.is_empty() {
        let first: String = violations[0].try_get("", "table").unwrap_or_default();
        return Err(import_error(format!(
            "{} broken references after import (first in {first})",
            violations.len()
        )));
    }
    txn.commit().await?;
    Ok(ImportReport {
        tables: report,
        dropped_columns,
        conversions,
    })
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;
