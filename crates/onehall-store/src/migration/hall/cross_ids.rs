//! P5 (standalone only): cross-hall grants are keyed by hall id, not name, and
//! carry a permission tier. Name-keyed rows from P4 are converted: the id is
//! looked up among the registered branches; a row whose hall is not known yet
//! (for example the headquarters, seen from a branch) keeps its name as an
//! unresolved key and is adopted by id the first time that hall's frame
//! arrives. Also adds the table of halls seen on the link and the tier a queue
//! item was accepted under.
use sea_orm_migration::prelude::*;

pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261202_000001_cross_ids"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for s in [
            // `hall_key` is the hall id, or `name:<name>` while the id is not known.
            "CREATE TABLE hall_cross_grant_v2 (\
             grant_id TEXT PRIMARY KEY NOT NULL, hall_key TEXT NOT NULL,\
             origin_hall TEXT NOT NULL, origin_member TEXT NOT NULL DEFAULT '*',\
             tier TEXT NOT NULL DEFAULT 'all' CHECK(tier IN ('all','workspace')),\
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             revision INTEGER NOT NULL CHECK(revision > 0),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL, revoked_at TEXT,\
             UNIQUE(hall_key, origin_member))",
            "INSERT INTO hall_cross_grant_v2(grant_id,hall_key,origin_hall,origin_member,tier,enabled,\
             revision,created_at,updated_at,revoked_at) \
             SELECT g.grant_id, COALESCE((SELECT p.hall_id FROM hall_cross_peer p WHERE p.name=g.origin_hall),\
             'name:'||g.origin_hall), g.origin_hall, g.origin_member, 'all', g.enabled, g.revision,\
             g.created_at, g.updated_at, g.revoked_at FROM hall_cross_grant g",
            "DROP TABLE hall_cross_grant",
            "ALTER TABLE hall_cross_grant_v2 RENAME TO hall_cross_grant",
            // Halls whose frames reached this hall, by the id the relay stamped.
            "CREATE TABLE hall_cross_known (\
             hall_id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL, seen_at TEXT NOT NULL)",
            "ALTER TABLE hall_cross_queue ADD COLUMN tier TEXT NOT NULL DEFAULT 'all' \
             CHECK(tier IN ('all','workspace'))",
            // The tier a cross-hall run is held to when it is below `all`.
            "CREATE TABLE hall_cross_run_tier (\
             task_id TEXT PRIMARY KEY NOT NULL REFERENCES hall_task(task_id) ON DELETE CASCADE,\
             tier TEXT NOT NULL CHECK(tier IN ('all','workspace')))",
        ] {
            db.execute_unprepared(s).await?;
        }
        Ok(())
    }
    /// Back to name keys; a grant's tier is lost (everything was `all` then).
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for s in [
            "CREATE TABLE hall_cross_grant_v1 (\
             grant_id TEXT PRIMARY KEY NOT NULL, origin_hall TEXT NOT NULL,\
             origin_member TEXT NOT NULL DEFAULT '*',\
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             revision INTEGER NOT NULL CHECK(revision > 0),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL, revoked_at TEXT,\
             UNIQUE(origin_hall, origin_member))",
            "INSERT OR IGNORE INTO hall_cross_grant_v1(grant_id,origin_hall,origin_member,enabled,revision,\
             created_at,updated_at,revoked_at) SELECT grant_id,origin_hall,origin_member,enabled,revision,\
             created_at,updated_at,revoked_at FROM hall_cross_grant",
            "DROP TABLE hall_cross_grant",
            "ALTER TABLE hall_cross_grant_v1 RENAME TO hall_cross_grant",
            "DROP TABLE hall_cross_known",
            "DROP TABLE hall_cross_run_tier",
            "ALTER TABLE hall_cross_queue DROP COLUMN tier",
        ] {
            db.execute_unprepared(s).await?;
        }
        Ok(())
    }
}
