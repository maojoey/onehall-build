//! Storage errors. Shape copied from Codeg's `db::error::DbError`
//! (feat/hall 62e8bdb4c `src-tauri/src/db/error.rs`) so moved code keeps its
//! variants.
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("migration error: {0}")]
    Migration(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("validation error: {0}")]
    Validation(String),
    /// A write another row's claim on a unique key makes impossible; the
    /// caller must abandon the operation, not retry it.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The legacy database cannot be imported (wrong file, newer schema,
    /// target not empty, row counts differ after copying).
    #[error("import error: {0}")]
    Import(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl Serialize for StoreError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}
