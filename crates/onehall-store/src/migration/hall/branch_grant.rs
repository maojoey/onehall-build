// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/grant_migration.rs
use sea_orm_migration::prelude::*;
pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261118_000001_branch_grant"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in [
            "CREATE TABLE hall_branch_grant (\
             grant_id TEXT PRIMARY KEY NOT NULL,\
             issuer_id TEXT NOT NULL UNIQUE REFERENCES hall_branch_trust(issuer_id) ON DELETE RESTRICT,\
             tier TEXT NOT NULL CHECK(tier IN ('read_only','workspace','all')),\
             auto_start INTEGER NOT NULL CHECK(auto_start IN (0,1)),\
             rules TEXT NOT NULL,\
             max_running INTEGER NOT NULL CHECK(max_running BETWEEN 1 AND 8),\
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             revision INTEGER NOT NULL CHECK(revision > 0),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE TABLE hall_branch_grant_workspace (\
             grant_id TEXT NOT NULL REFERENCES hall_branch_grant(grant_id) ON DELETE CASCADE,\
             member_id TEXT NOT NULL REFERENCES hall_member(member_id) ON DELETE RESTRICT,\
             name TEXT NOT NULL,\
             PRIMARY KEY(grant_id,member_id), UNIQUE(grant_id,name))",
            // One row per intake the rule looked at; the grant revision and tier
            // are frozen here so the ledger shows which rule approved a task.
            "CREATE TABLE hall_branch_grant_run (\
             issuer_id TEXT NOT NULL, dispatch_id TEXT NOT NULL,\
             grant_id TEXT NOT NULL REFERENCES hall_branch_grant(grant_id) ON DELETE RESTRICT,\
             grant_revision INTEGER NOT NULL CHECK(grant_revision > 0),\
             tier TEXT NOT NULL CHECK(tier IN ('read_only','workspace','all')),\
             task_id TEXT UNIQUE REFERENCES hall_task(task_id) ON DELETE RESTRICT,\
             state TEXT NOT NULL CHECK(state IN ('accepted','approved','started','manual','rejected','failed')),\
             queued_revision INTEGER, reason TEXT NOT NULL,\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL,\
             PRIMARY KEY(issuer_id,dispatch_id),\
             FOREIGN KEY(issuer_id,dispatch_id) REFERENCES hall_branch_inbox(issuer_id,dispatch_id) ON DELETE RESTRICT)",
            "CREATE INDEX hall_branch_grant_run_state ON hall_branch_grant_run(state,updated_at)",
        ] {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT 1 FROM hall_branch_grant_run LIMIT 1",
            ))
            .await?
            .is_some()
        {
            return Err(DbErr::Custom(
                "Branch grant history cannot be discarded by downgrade".into(),
            ));
        }
        for table in [
            "hall_branch_grant_run",
            "hall_branch_grant_workspace",
            "hall_branch_grant",
        ] {
            db.execute_unprepared(&format!("DROP TABLE {table}")).await?;
        }
        Ok(())
    }
}
