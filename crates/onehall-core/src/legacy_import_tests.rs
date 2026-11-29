//! Import of a sample OneHall 0.40.x database built in a temp dir. The real
//! domain writes the hall rows; the file is then given Codeg's extra host
//! columns and tables so it looks like a database 0.40.1 left behind.
use crate::branches::{model::RegisterBranchInput, service as branches};
use crate::members::tests::members_tests::server;
use crate::tasks::queue::QueueHost;
use crate::tasks::tasks_tests::{fixture, input, post, value};
use crate::team::mailbox::bind_pm;
use onehall_store::import::import_legacy;
use onehall_store::testing::{fresh_disk_db, fresh_in_memory_db};
use onehall_store::StoreError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use sha2::{Digest, Sha256};

fn sql(s: &str) -> Statement {
    Statement::from_string(DbBackend::Sqlite, s.to_string())
}

pub(crate) async fn build_legacy(dir: &std::path::Path) -> std::path::PathBuf {
    let db = fresh_disk_db(dir).await;
    let conn = db.conn.clone();
    let server = server(db, dir);
    let (pm, _) = fixture(&server, dir, "pm").await;
    let (worker, snapshot) = fixture(&server, dir, "worker").await;
    let task = value(post(&server, "hall_create_task", input(&worker, &snapshot)).await);
    QueueHost::new(conn.clone(), 2)
        .unwrap()
        .enqueue(
            task["taskId"].as_str().unwrap(),
            1,
            &uuid::Uuid::new_v4().to_string(),
        )
        .await
        .unwrap();
    bind_pm(&conn, Some(pm["memberId"].as_str().unwrap().into()), 1)
        .await
        .unwrap();
    branches::register(
        &conn,
        RegisterBranchInput {
            name: "Branch A".into(),
            base_url: "http://127.0.0.1:3080".into(),
            token: "branch-secret".into(),
            headers: vec![],
        },
    )
    .await
    .unwrap();
    // What Codeg 0.40.1 has on top of the hall schema.
    for s in [
        "ALTER TABLE assistant ADD COLUMN avatar TEXT",
        "ALTER TABLE folder ADD COLUMN color TEXT",
        "INSERT INTO folder(name,path,created_at,updated_at,color) \
         VALUES('demo','/tmp/onehall-demo','2026-01-01','2026-01-01','red')",
        "INSERT INTO assistant(uid,name,agent_type,created_at,updated_at,avatar) \
         VALUES('a1','Helper','claude_code','2026-01-01','2026-01-01','x.png')",
        "CREATE TABLE conversation(id INTEGER PRIMARY KEY, title TEXT)",
        "INSERT INTO conversation(title) VALUES('codeg only')",
        "INSERT INTO seaql_migrations(version,applied_at) VALUES('m20260420_000001_upstream040',0)",
        "PRAGMA wal_checkpoint(TRUNCATE)",
    ] {
        conn.execute(sql(s)).await.unwrap();
    }
    conn.close().await.unwrap();
    dir.join("source.db")
}

fn digest(path: &std::path::Path) -> Vec<u8> {
    Sha256::digest(std::fs::read(path).unwrap()).to_vec()
}

#[tokio::test]
async fn a_sample_040_database_imports_whole_and_stays_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = build_legacy(dir.path()).await;
    let before = digest(&legacy);

    let target = fresh_in_memory_db().await;
    let report = import_legacy(&legacy, &target).await.unwrap();
    for t in &report.tables {
        assert_eq!(t.legacy_rows, t.imported_rows, "{}", t.table);
    }
    let rows = |name: &str| {
        report
            .tables
            .iter()
            .find(|t| t.table == name)
            .unwrap_or_else(|| panic!("{name} not imported"))
            .imported_rows
    };
    for table in [
        "assistant",
        "folder",
        "hall_member",
        "hall_execution_snapshot",
        "hall_task",
        "hall_task_attempt",
        "hall_task_event",
        "hall_task_history",
        "remote_workspace_connection",
        "hall_role_binding",
        "hall_branch",
    ] {
        assert!(rows(table) > 0, "{table} is empty");
    }
    assert!(report.tables.iter().all(|t| t.table != "conversation"));
    assert!(report.dropped_columns.contains(&"assistant.avatar".to_string()));
    assert!(report.dropped_columns.contains(&"folder.color".to_string()));

    // The PM binding came across, not the fresh seed.
    let pm = target
        .conn
        .query_one(sql("SELECT member_id FROM hall_role_binding WHERE role='pm'"))
        .await
        .unwrap()
        .unwrap()
        .try_get::<Option<String>>("", "member_id")
        .unwrap();
    assert!(pm.is_some());

    assert_eq!(digest(&legacy), before, "legacy file changed");
    // No write-ahead data either. (SQLite may create an index-only `-shm`
    // for any reader of a WAL database; it holds no data.)
    let wal = dir.path().join("source.db-wal");
    assert!(!wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0);

    // A second import into the now filled database is refused whole.
    assert!(matches!(
        import_legacy(&legacy, &target).await,
        Err(StoreError::Conflict(_))
    ));

    // And a fresh disk target behaves the same as memory.
    let other = tempfile::tempdir().unwrap();
    let disk = fresh_disk_db(other.path()).await;
    let again = import_legacy(&legacy, &disk).await.unwrap();
    assert_eq!(again.tables, report.tables);
}
