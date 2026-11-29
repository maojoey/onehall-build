// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/pull_turn_migration.rs
use sea_orm_migration::prelude::*;
pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261119_000002_pull_turn"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Each follow-up message of a pulled session is one more dispatch. A
        // row names the session it belongs to and the earlier conversation it
        // continues, fixed when the message is accepted. Turn 0, the first
        // message, has no row: its dispatch id is the session id.
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE hall_pull_turn (\
                 issuer_id TEXT NOT NULL, session_id TEXT NOT NULL,\
                 turn_no INTEGER NOT NULL CHECK(turn_no > 0),\
                 dispatch_id TEXT NOT NULL,\
                 resume_conversation INTEGER NOT NULL, resume_session TEXT NOT NULL,\
                 created_at TEXT NOT NULL,\
                 PRIMARY KEY(issuer_id,session_id,turn_no),\
                 UNIQUE(issuer_id,dispatch_id))",
            )
            .await
            .map(|_| ())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE hall_pull_turn")
            .await
            .map(|_| ())
    }
}
