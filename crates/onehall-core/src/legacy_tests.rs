//! Conversion at import: restricted snapshots and read_only rules.
use crate::legacy_import_tests::build_legacy;
use onehall_store::testing::fresh_in_memory_db;
use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};

fn sql(s: &str) -> Statement {
    Statement::from_string(DbBackend::Sqlite, s.to_string())
}
async fn text(db: &sea_orm::DatabaseConnection, q: &str) -> String {
    let row = db.query_one(sql(q)).await.unwrap().unwrap();
    row.try_get::<String>("", "v")
        .or_else(|_| row.try_get::<i64>("", "v").map(|n| n.to_string()))
        .unwrap()
}

/// Turns the sample's worker snapshot into what 0.40.x stored for a
/// restricted member (different digest, frozen capabilities) and adds two
/// `read_only` rules: one over a Codex member, one over a Claude member.
async fn make_old(path: &std::path::Path) -> (String, String, String) {
    // Not `Database::open_file`: the legacy file has Codeg's migration marker.
    let conn = sea_orm::Database::connect(format!("sqlite://{}?mode=rw", path.display()))
        .await
        .unwrap();
    let c = &conn;
    let id = text(c, "SELECT s.snapshot_id AS v FROM hall_execution_snapshot s JOIN hall_task t ON t.snapshot_id=s.snapshot_id").await;
    let original = text(c, &format!("SELECT snapshot_version AS v FROM hall_execution_snapshot WHERE snapshot_id='{id}'")).await;
    let payload = text(c, &format!("SELECT payload AS v FROM hall_execution_snapshot WHERE snapshot_id='{id}'")).await;
    let mut value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    value["declaration"]["execution_mode"] = "restricted".into();
    value["execution_capabilities"] = serde_json::json!({"legacy": true});
    let old = "ab".repeat(32);
    let members = c
        .query_all(sql("SELECT member_id AS v FROM hall_member ORDER BY member_id"))
        .await
        .unwrap();
    let m: Vec<String> = members.iter().map(|r| r.try_get("", "v").unwrap()).collect();
    let txn = c.begin().await.unwrap();
    txn.execute(sql("PRAGMA defer_foreign_keys=ON")).await.unwrap();
    for t in ["hall_task", "hall_task_attempt"] {
        let _ = txn
            .execute(sql(&format!(
                "UPDATE {t} SET snapshot_version='{old}' WHERE snapshot_id='{id}'"
            )))
            .await;
    }
    txn.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "UPDATE hall_execution_snapshot SET payload=?, snapshot_version=? WHERE snapshot_id=?",
        [value.to_string().into(), old.clone().into(), id.clone().into()],
    ))
    .await
    .unwrap();
    // A Codex member and a Claude member, each with a read_only rule.
    txn.execute(sql(&format!(
        "UPDATE hall_member SET engine='codex' WHERE member_id='{}'",
        m[0]
    )))
    .await
    .unwrap();
    txn.execute(sql(&format!(
        "UPDATE hall_member SET engine='claude_code' WHERE member_id='{}'",
        m[1]
    )))
    .await
    .unwrap();
    for (n, member) in m.iter().enumerate() {
        let issuer = format!("issuer-{n}");
        txn.execute(sql(&format!(
            "INSERT INTO hall_branch_trust VALUES('{issuer}','Sender {n}','h',1,1,'2026-01-01','2026-01-01')"
        )))
        .await
        .unwrap();
        txn.execute(sql(&format!(
            "INSERT INTO hall_branch_grant(grant_id,issuer_id,tier,auto_start,rules,max_running,enabled,revision,created_at,updated_at) \
             VALUES('grant-{n}','{issuer}','read_only',0,'',1,1,3,'2026-01-01','2026-01-01')"
        )))
        .await
        .unwrap();
        txn.execute(sql(&format!(
            "INSERT INTO hall_branch_grant_workspace VALUES('grant-{n}','{member}','ws{n}')"
        )))
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();
    c.execute(sql("PRAGMA wal_checkpoint(TRUNCATE)")).await.unwrap();
    conn.close().await.unwrap();
    (id, original, old)
}

#[tokio::test]
async fn import_converts_restricted_snapshots_and_read_only_rules_and_reports_each() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = build_legacy(dir.path()).await;
    let (id, original, old) = make_old(&legacy).await;

    let target = fresh_in_memory_db().await;
    let report = crate::legacy::import(&legacy, &target).await.unwrap();
    let c = &target.conn;
    let version = text(c, &format!("SELECT snapshot_version AS v FROM hall_execution_snapshot WHERE snapshot_id='{id}'")).await;
    assert_ne!(version, old);
    assert_eq!(version, original, "removing the legacy fields gives back the plain snapshot");
    let payload = text(c, &format!("SELECT payload AS v FROM hall_execution_snapshot WHERE snapshot_id='{id}'")).await;
    assert!(!payload.contains("restricted") && !payload.contains("legacy"));
    assert_eq!(
        text(c, &format!("SELECT COUNT(*) AS v FROM hall_task WHERE snapshot_id='{id}' AND snapshot_version='{version}'")).await,
        "1"
    );
    assert_eq!(text(c, "SELECT tier AS v FROM hall_branch_grant WHERE grant_id='grant-0'").await, "workspace");
    assert_eq!(text(c, "SELECT tier AS v FROM hall_branch_grant WHERE grant_id='grant-1'").await, "all");
    assert_eq!(text(c, "SELECT revision AS v FROM hall_branch_grant WHERE grant_id='grant-0'").await, "4");
    let lines = report.conversions.join("\n");
    assert!(lines.contains("grant-0") && lines.contains("read_only -> workspace"), "{lines}");
    assert!(lines.contains("grant-1") && lines.contains("read_only -> all"), "{lines}");
    assert!(lines.contains(&id) && lines.contains("restricted removed"), "{lines}");
    assert_eq!(report.conversions.len(), 3, "{lines}");

    // The converted snapshot restores like any other.
    let member = text(c, &format!("SELECT member_id AS v FROM hall_execution_snapshot WHERE snapshot_id='{id}'")).await;
    let listed = crate::members::hall_list_member_snapshots_core(c, member).await.unwrap();
    assert!(listed
        .iter()
        .any(|s| serde_json::to_value(s).unwrap()["snapshotId"] == id.as_str()));
}

#[tokio::test]
async fn a_plain_import_leaves_everything_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = build_legacy(dir.path()).await;
    make_old(&legacy).await;
    let target = fresh_in_memory_db().await;
    let report = onehall_store::import::import_legacy(&legacy, &target).await.unwrap();
    assert!(report.conversions.is_empty());
    assert_eq!(
        text(&target.conn, "SELECT tier AS v FROM hall_branch_grant WHERE grant_id='grant-0'").await,
        "read_only"
    );
}
