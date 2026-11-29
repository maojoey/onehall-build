// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/owner_migration.rs
use sea_orm_migration::prelude::*;
pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261119_000004_grant_read_owner"
    }
}
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Whether this sender may read the owner's own conversations in the
        // workspaces the rule opens. Off unless the owner turns it on.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE hall_branch_grant ADD COLUMN read_owner_sessions INTEGER NOT NULL \
                 DEFAULT 0 CHECK(read_owner_sessions IN (0,1))",
            )
            .await
            .map(|_| ())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE hall_branch_grant DROP COLUMN read_owner_sessions")
            .await
            .map(|_| ())
    }
}
