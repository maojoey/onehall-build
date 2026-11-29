//! SQL for `hall_xfer`: one row per file moving between halls, at each end.
use super::store::{now, sql, storage};
use crate::error::HallError;
use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult};
use serde::Serialize;

#[derive(Clone, Debug, Serialize, FromQueryResult, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Xfer {
    pub xfer_id: String,
    pub peer: String,
    /// `send` or `recv`.
    pub direction: String,
    pub request_id: String,
    /// `attachment` (goes with a dispatch) or `result` (comes back).
    pub kind: String,
    pub name: String,
    pub size: i64,
    pub sha256: String,
    /// Sending: the file. Receiving: where it ends up.
    pub path: String,
    /// `pending`, `active`, `complete`, `failed`, `cancelled`.
    pub status: String,
    pub reason: String,
    pub retries: i64,
    pub created_at: String,
    pub updated_at: String,
}
pub const COLS: &str =
    "xfer_id,peer,direction,request_id,kind,name,size,sha256,path,status,reason,retries,created_at,updated_at";

impl Xfer {
    pub fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "active")
    }
    pub fn recv(&self) -> bool {
        self.direction == "recv"
    }
    pub fn size(&self) -> u64 {
        self.size.max(0) as u64
    }
}

/// `false`: a row with this key already exists (and was left alone).
pub async fn insert(db: &DatabaseConnection, x: &Xfer) -> Result<bool, HallError> {
    let n = db
        .execute(sql(
            "INSERT OR IGNORE INTO hall_xfer(xfer_id,peer,direction,request_id,kind,name,size,sha256,path,\
             status,reason,retries,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            vec![
                x.xfer_id.clone().into(),
                x.peer.clone().into(),
                x.direction.clone().into(),
                x.request_id.clone().into(),
                x.kind.clone().into(),
                x.name.clone().into(),
                x.size.into(),
                x.sha256.clone().into(),
                x.path.clone().into(),
                x.status.clone().into(),
                x.reason.clone().into(),
                x.retries.into(),
                x.created_at.clone().into(),
                x.updated_at.clone().into(),
            ],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    Ok(n == 1)
}

pub async fn get(db: &DatabaseConnection, xfer_id: &str, direction: &str, peer: &str) -> Result<Option<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer WHERE xfer_id=? AND direction=? AND peer=?"),
        vec![xfer_id.into(), direction.into(), peer.into()],
    ))
    .one(db)
    .await
    .map_err(storage)
}

pub async fn find(db: &DatabaseConnection, xfer_id: &str, direction: &str) -> Result<Vec<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer WHERE xfer_id=? AND direction=?"),
        vec![xfer_id.into(), direction.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn for_request(db: &DatabaseConnection, request_id: &str) -> Result<Vec<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer WHERE request_id=? ORDER BY created_at,name"),
        vec![request_id.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn open(db: &DatabaseConnection, direction: &str) -> Result<Vec<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer WHERE direction=? AND status IN ('pending','active') ORDER BY created_at"),
        vec![direction.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

pub async fn list(db: &DatabaseConnection, limit: i64) -> Result<Vec<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer ORDER BY created_at DESC, name LIMIT ?"),
        vec![limit.clamp(1, 1000).into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Open rows nobody has touched since `before`.
pub async fn stale(db: &DatabaseConnection, before: &str) -> Result<Vec<Xfer>, HallError> {
    Xfer::find_by_statement(sql(
        &format!("SELECT {COLS} FROM hall_xfer WHERE status IN ('pending','active') AND updated_at<?"),
        vec![before.into()],
    ))
    .all(db)
    .await
    .map_err(storage)
}

/// Moves a row to a final state. Only an open row moves: a finished one
/// stays as it ended. `false`: it was not open.
pub async fn finish(db: &DatabaseConnection, x: &Xfer, status: &str, reason: &str) -> Result<bool, HallError> {
    let n = db
        .execute(sql(
            "UPDATE hall_xfer SET status=?,reason=?,updated_at=? WHERE xfer_id=? AND direction=? AND peer=? \
             AND status IN ('pending','active')",
            vec![status.into(), reason.into(), now().into(), x.xfer_id.clone().into(), x.direction.clone().into(), x.peer.clone().into()],
        ))
        .await
        .map_err(storage)?
        .rows_affected();
    Ok(n == 1)
}

/// The peer says it has nothing of this file: the sender starts again.
pub async fn reopen(db: &DatabaseConnection, x: &Xfer) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_xfer SET status='active',reason='',updated_at=? WHERE xfer_id=? AND direction=? AND peer=? \
         AND status IN ('pending','active','complete')",
        vec![now().into(), x.xfer_id.clone().into(), x.direction.clone().into(), x.peer.clone().into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// Marks a row as moving and shows it is alive.
pub async fn touch(db: &DatabaseConnection, x: &Xfer) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_xfer SET status=CASE WHEN status='pending' THEN 'active' ELSE status END,updated_at=? \
         WHERE xfer_id=? AND direction=? AND peer=? AND status IN ('pending','active')",
        vec![now().into(), x.xfer_id.clone().into(), x.direction.clone().into(), x.peer.clone().into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

pub async fn set_retries(db: &DatabaseConnection, x: &Xfer, retries: i64, reason: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_xfer SET retries=?,reason=?,updated_at=? WHERE xfer_id=? AND direction=? AND peer=?",
        vec![retries.into(), reason.into(), now().into(), x.xfer_id.clone().into(), x.direction.clone().into(), x.peer.clone().into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}

/// Recounts the files still on their way for one request, on the queue item
/// that waits for them and on the outbox row that sent them.
pub async fn refresh_counts(db: &DatabaseConnection, request_id: &str) -> Result<(), HallError> {
    db.execute(sql(
        "UPDATE hall_cross_queue SET files_pending=(SELECT COUNT(*) FROM hall_xfer x WHERE x.direction='recv' \
         AND x.kind='attachment' AND x.request_id=hall_cross_queue.request_id AND x.peer=hall_cross_queue.origin_hall \
         AND x.status IN ('pending','active')) WHERE request_id=?",
        vec![request_id.into()],
    ))
    .await
    .map_err(storage)?;
    db.execute(sql(
        "UPDATE hall_cross_outbox SET \
         files_pending=(SELECT COUNT(*) FROM hall_xfer x WHERE x.direction='send' AND x.kind='attachment' \
           AND x.request_id=hall_cross_outbox.request_id AND x.status IN ('pending','active')), \
         result_pending=(SELECT COUNT(*) FROM hall_xfer x WHERE x.direction='recv' AND x.kind='result' \
           AND x.request_id=hall_cross_outbox.request_id AND x.status IN ('pending','active')) WHERE request_id=?",
        vec![request_id.into()],
    ))
    .await
    .map_err(storage)?;
    Ok(())
}
