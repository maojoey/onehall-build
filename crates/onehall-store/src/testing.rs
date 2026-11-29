//! Fresh databases for unit tests in this and other crates. Names follow
//! Codeg's `db::test_helpers` so moved tests read the same.
use std::path::Path;

use crate::Database;

/// On-disk database `<dir>/source.db`, migrations applied. Needed where a
/// test reopens the file or uses several connections.
pub async fn fresh_disk_db(dir: &Path) -> Database {
    let path = dir.join("source.db");
    let conn = sea_orm::Database::connect(crate::sqlite_url(&path, "rwc"))
        .await
        .expect("open disk db");
    crate::apply_pragmas(&conn).await.expect("pragmas");
    crate::migrate(&conn).await.expect("run migrations");
    Database { conn }
}

/// Private in-memory database, migrations applied.
pub async fn fresh_in_memory_db() -> Database {
    Database::open_memory().await.expect("open in-memory db")
}
