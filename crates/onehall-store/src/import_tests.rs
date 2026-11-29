//! Refusals only. The full copy with real hall rows is tested in onehall-core
//! (`legacy_import_tests.rs`), where the domain can produce valid rows.
use super::*;
use crate::testing::fresh_disk_db;

#[tokio::test]
async fn a_missing_file_is_refused_and_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let target = Database::open_memory().await.unwrap();
    let missing = dir.path().join("codeg.db");
    assert!(matches!(
        import_legacy(&missing, &target).await,
        Err(StoreError::Import(_))
    ));
    assert!(!missing.exists());
}

#[tokio::test]
async fn a_database_without_the_040_hall_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = fresh_disk_db(dir.path()).await;
    legacy
        .conn
        .execute(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "DELETE FROM seaql_migrations WHERE version=?",
            [REQUIRED_LEGACY_MIGRATION.into()],
        ))
        .await
        .unwrap();
    legacy.conn.close().await.unwrap();
    let target = Database::open_memory().await.unwrap();
    let err = import_legacy(&dir.path().join("source.db"), &target)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("0.40.1"), "{err}");
}

#[tokio::test]
async fn an_empty_040_database_imports_only_its_seed_rows() {
    let dir = tempfile::tempdir().unwrap();
    fresh_disk_db(dir.path()).await.conn.close().await.unwrap();
    let target = Database::open_memory().await.unwrap();
    let report = import_legacy(&dir.path().join("source.db"), &target)
        .await
        .unwrap();
    assert!(report.tables.len() > 20);
    for t in &report.tables {
        // The two seeded singletons exist on both sides and are carried over.
        let seeded = SEEDED.iter().any(|(name, _)| *name == t.table);
        assert_eq!(t.legacy_rows, i64::from(seeded), "{}", t.table);
        assert_eq!(t.imported_rows, t.legacy_rows, "{}", t.table);
    }
    assert!(report.dropped_columns.is_empty());
}
