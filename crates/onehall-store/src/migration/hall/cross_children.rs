use sea_orm_migration::prelude::*;

pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str { "onehall_m20261214_000001_cross_children" }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("ALTER TABLE hall_task ADD COLUMN cross_child INTEGER NOT NULL DEFAULT 0 CHECK(cross_child IN (0,1))").await?;
        db.execute_unprepared("ALTER TABLE hall_task_attempt ADD COLUMN cross_child INTEGER NOT NULL DEFAULT 0 CHECK(cross_child IN (0,1))").await?;
        db.execute_unprepared("CREATE UNIQUE INDEX hall_attempt_one_local_member ON hall_task_attempt(member_id) WHERE cross_child=0 AND status IN ('starting','running','awaiting_permission','cancel_requested')").await?;
        db.execute_unprepared("DROP INDEX hall_attempt_one_active_member").await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        // Refuse downgrading while concurrent attempts still need the new scheduler.
        db.execute_unprepared("CREATE UNIQUE INDEX hall_attempt_one_active_member ON hall_task_attempt(member_id) WHERE status IN ('starting','running','awaiting_permission','cancel_requested')").await?;
        db.execute_unprepared("DROP INDEX hall_attempt_one_local_member").await?;
        db.execute_unprepared("ALTER TABLE hall_task_attempt DROP COLUMN cross_child").await?;
        db.execute_unprepared("ALTER TABLE hall_task DROP COLUMN cross_child").await?;
        Ok(())
    }
}
