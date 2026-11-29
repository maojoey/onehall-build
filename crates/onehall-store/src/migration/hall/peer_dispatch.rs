// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/peer/migration.rs
use sea_orm_migration::prelude::*;
pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261119_000003_peer_dispatch"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in [
            // One switch for the whole computer: off until its owner turns it
            // on, and then only the sessions listed below may dispatch.
            "CREATE TABLE hall_peer_setting (\
             id INTEGER PRIMARY KEY NOT NULL CHECK(id = 1),\
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             updated_at TEXT NOT NULL)",
            "INSERT INTO hall_peer_setting(id,enabled,updated_at) VALUES(1,0,'1970-01-01T00:00:00.000Z')",
            "CREATE TABLE hall_peer_session (\
             conversation_id INTEGER PRIMARY KEY NOT NULL,\
             created_at TEXT NOT NULL)",
        ] {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for table in ["hall_peer_session", "hall_peer_setting"] {
            db.execute_unprepared(&format!("DROP TABLE {table}")).await?;
        }
        Ok(())
    }
}
