//! OneHall storage: one SQLite file (`<data dir>/onehall.db`) opened through
//! SeaORM, the schema migrations, and a read-only importer for the `hall_*`
//! tables of a OneHall 0.40.x (Codeg-based) database.
//!
//! Public surface:
//! - [`Database`]: open a file or in-memory database, migrations applied.
//! - [`migrate`] / [`migration::Migrator`]: the migration entry point.
//! - [`StoreError`]: the storage error type.
//! - [`ids`] and [`time`]: ID and timestamp types shared by every crate.
//! - [`testing`]: fresh databases for unit tests.

pub mod entities;
pub mod import;
pub mod error;
pub mod ids;
pub mod migration;
pub mod service;
pub mod testing;
pub mod time;

use std::path::Path;
use std::time::Duration;

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database as SeaDatabase, DatabaseConnection, DbBackend,
    Statement,
};
use sea_orm_migration::MigratorTrait;

pub use error::StoreError;
pub use migration::Migrator;

/// File name of the database inside a OneHall data directory.
pub const DATABASE_FILE: &str = "onehall.db";

/// An open OneHall database. Migrations have been applied.
pub struct Database {
    pub conn: DatabaseConnection,
}

impl Database {
    /// Open (or create) `<data_dir>/onehall.db`.
    pub async fn open(data_dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir)?;
        Self::open_file(&data_dir.join(DATABASE_FILE)).await
    }

    /// Open (or create) the database at `path`.
    ///
    /// Migrations run on one dedicated connection first: SeaORM spreads a
    /// migration's statements across pooled connections, and a connection
    /// whose cached schema predates an `ALTER TABLE` fails on the new column.
    pub async fn open_file(path: &Path) -> Result<Self, StoreError> {
        let url = sqlite_url(path, "rwc");
        let mut migrate_opts = ConnectOptions::new(url.clone());
        migrate_opts
            .max_connections(1)
            .min_connections(1)
            .connect_timeout(Duration::from_secs(10))
            .sqlx_logging(false);
        let migrate_conn = SeaDatabase::connect(migrate_opts).await?;
        apply_pragmas(&migrate_conn).await?;
        migrate(&migrate_conn).await?;
        migrate_conn.close().await?;
        // The database holds credential hashes and task text: the owner only.
        // SQLite gives -wal and -shm the mode of this file.
        restrict_to_owner(path);

        let mut opts = ConnectOptions::new(url);
        opts.max_connections(5)
            .min_connections(1)
            .connect_timeout(Duration::from_secs(10))
            .idle_timeout(Duration::from_secs(300))
            .sqlx_logging(false);
        let conn = SeaDatabase::connect(opts).await?;
        apply_pragmas(&conn).await?;
        Ok(Self { conn })
    }

    /// A private in-memory database (one connection), migrations applied.
    pub async fn open_memory() -> Result<Self, StoreError> {
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).min_connections(1).sqlx_logging(false);
        let conn = SeaDatabase::connect(opts).await?;
        execute(&conn, "PRAGMA foreign_keys=ON;").await?;
        migrate(&conn).await?;
        Ok(Self { conn })
    }
}

/// `0600` on a unix database file (a no-op elsewhere or when it is missing).
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Apply every pending migration.
pub async fn migrate(conn: &DatabaseConnection) -> Result<(), StoreError> {
    Migrator::up(conn, None)
        .await
        .map_err(|e| StoreError::Migration(e.to_string()))?;
    // 0.2.5 rejects unknown entries in the migration ledger on rollback.
    // Keep this optional metadata in a table older clients can ignore.
    execute(conn, "CREATE TABLE IF NOT EXISTS hall_cross_dispatch_origin (
        request_id TEXT PRIMARY KEY REFERENCES hall_cross_outbox(request_id) ON DELETE CASCADE,
        session TEXT NOT NULL
    )").await
}

/// `sqlite:` URL for `path`. Encoded because canonical Windows paths contain
/// `?` (`\\?\`) and directory names may contain URL delimiters.
pub fn sqlite_url(path: &Path, mode: &str) -> String {
    format!(
        "sqlite:{}?mode={mode}",
        urlencoding::encode(&path.to_string_lossy())
    )
}

/// `journal_mode=WAL` persists in the file; the rest are per connection.
async fn apply_pragmas(conn: &DatabaseConnection) -> Result<(), StoreError> {
    for pragma in [
        "PRAGMA journal_mode=WAL;",
        "PRAGMA busy_timeout=5000;",
        "PRAGMA synchronous=NORMAL;",
        "PRAGMA foreign_keys=ON;",
        "PRAGMA cache_size=-8000;",
    ] {
        execute(conn, pragma).await?;
    }
    Ok(())
}

async fn execute(conn: &DatabaseConnection, sql: &str) -> Result<(), StoreError> {
    conn.execute(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_database_opens_twice_and_keeps_wal() {
        let dir = tempfile::tempdir().unwrap();
        let first = Database::open(dir.path()).await.unwrap();
        first.conn.close().await.unwrap();
        let again = Database::open(dir.path()).await.unwrap();
        let row = again
            .conn
            .query_one(Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA journal_mode;".to_owned(),
            ))
            .await
            .unwrap()
            .unwrap();
        let mode: String = row.try_get_by_index(0).unwrap();
        assert_eq!(mode, "wal");
        assert!(dir.path().join(DATABASE_FILE).exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_database_and_its_wal_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).await.unwrap();
        // Write something so the -wal and -shm files exist.
        execute(&db.conn, "CREATE TABLE t(x)").await.unwrap();
        execute(&db.conn, "INSERT INTO t VALUES(1)").await.unwrap();
        for name in ["onehall.db", "onehall.db-wal", "onehall.db-shm"] {
            let path = dir.path().join(name);
            if path.exists() {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{name}");
            }
        }
        assert!(dir.path().join("onehall.db-wal").exists());
    }

    #[test]
    fn url_encodes_delimiters() {
        let url = sqlite_url(Path::new("/tmp/a?b#c/onehall.db"), "ro");
        assert!(url.starts_with("sqlite:"));
        assert!(url.ends_with("?mode=ro"));
        assert!(!url["sqlite:".len()..url.len() - "?mode=ro".len()].contains('?'));
    }
}
