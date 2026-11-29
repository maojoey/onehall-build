// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/pull_migration.rs
use sea_orm_migration::prelude::*;
pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261119_000001_branch_pull"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in [
            // Headquarters side: one pull credential per branch, hashed. The
            // receiver columns hold the single live lease.
            "CREATE TABLE hall_pull_credential (\
             branch_id TEXT PRIMARY KEY NOT NULL REFERENCES hall_branch(id) ON DELETE CASCADE,\
             credential_hash TEXT NOT NULL,\
             receiver_id TEXT, lease_expires_at TEXT,\
             created_at TEXT NOT NULL)",
            // Work waiting for a branch to ask for it. `client_id` is the
            // sender's idempotency key; `uncertain` is never resent.
            "CREATE TABLE hall_pull_item (\
             item_id TEXT PRIMARY KEY NOT NULL,\
             branch_id TEXT NOT NULL REFERENCES hall_branch(id) ON DELETE CASCADE,\
             client_id TEXT NOT NULL,\
             request_hash TEXT NOT NULL,\
             operation TEXT NOT NULL CHECK(operation IN \
               ('start_session','send_message','read_session','list_sessions','stop_session')),\
             args TEXT NOT NULL,\
             status TEXT NOT NULL CHECK(status IN \
               ('queued','claimed','done','failed','expired','uncertain')),\
             delivery_hash TEXT, claimed_at TEXT,\
             result TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,\
             UNIQUE(branch_id,client_id))",
            "CREATE INDEX hall_pull_item_queue ON hall_pull_item(branch_id,status,created_at)",
            // Branch side: where to ask, and as which trusted sender the work
            // is filed. `branch_id` is the id headquarters gave this branch.
            "CREATE TABLE hall_pull_source (\
             issuer_id TEXT PRIMARY KEY NOT NULL REFERENCES hall_branch_trust(issuer_id) ON DELETE CASCADE,\
             base_url TEXT NOT NULL, branch_id TEXT NOT NULL, secret TEXT NOT NULL,\
             receiver_id TEXT NOT NULL, enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             created_at TEXT NOT NULL)",
            // Branch side: every item taken from headquarters, kept until its
            // reply is accepted, so a lost reply is resent and never re-run.
            "CREATE TABLE hall_pull_taken (\
             issuer_id TEXT NOT NULL REFERENCES hall_pull_source(issuer_id) ON DELETE CASCADE,\
             item_id TEXT NOT NULL, delivery_token TEXT NOT NULL,\
             operation TEXT NOT NULL, client_id TEXT NOT NULL, args TEXT NOT NULL,\
             outcome TEXT, replied INTEGER NOT NULL DEFAULT 0 CHECK(replied IN (0,1)),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL,\
             PRIMARY KEY(issuer_id,item_id))",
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
                "SELECT 1 FROM hall_pull_item LIMIT 1",
            ))
            .await?
            .is_some()
        {
            return Err(DbErr::Custom(
                "Queued branch work cannot be discarded by downgrade".into(),
            ));
        }
        for table in [
            "hall_pull_taken",
            "hall_pull_source",
            "hall_pull_item",
            "hall_pull_credential",
        ] {
            db.execute_unprepared(&format!("DROP TABLE {table}")).await?;
        }
        Ok(())
    }
}
