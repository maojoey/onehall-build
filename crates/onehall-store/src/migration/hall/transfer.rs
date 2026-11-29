//! Resumable file transfer (standalone, between P6 and P7): one row per file
//! moving between halls (`hall_xfer`), one per file a browser is uploading
//! (`hall_upload`), and counters on the queue and outbox that say how many
//! files are still on their way. How much of a file has arrived is the length
//! of its partial file on disk, never a number in a table.
use sea_orm_migration::prelude::*;

pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261203_000001_transfer"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for s in [
            // `peer` is the hall on the other end, as the request names it.
            // Send rows read `path`; receive rows end at `path` once complete.
            "CREATE TABLE hall_xfer (\
             xfer_id TEXT NOT NULL, peer TEXT NOT NULL,\
             direction TEXT NOT NULL CHECK(direction IN ('send','recv')),\
             request_id TEXT NOT NULL,\
             kind TEXT NOT NULL CHECK(kind IN ('attachment','result')),\
             name TEXT NOT NULL, size INTEGER NOT NULL CHECK(size >= 0), sha256 TEXT NOT NULL,\
             path TEXT NOT NULL,\
             status TEXT NOT NULL CHECK(status IN ('pending','active','complete','failed','cancelled')),\
             reason TEXT NOT NULL DEFAULT '',\
             retries INTEGER NOT NULL DEFAULT 0,\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL,\
             PRIMARY KEY(xfer_id, peer, direction))",
            "CREATE INDEX hall_xfer_request ON hall_xfer(request_id)",
            "CREATE INDEX hall_xfer_open ON hall_xfer(status, updated_at)",
            // A file a browser is sending in pieces. `client_key` lets the page
            // find its upload again after a reload.
            "CREATE TABLE hall_upload (\
             upload_id TEXT PRIMARY KEY NOT NULL, client_key TEXT NOT NULL DEFAULT '',\
             name TEXT NOT NULL, size INTEGER NOT NULL CHECK(size >= 0),\
             sha256 TEXT NOT NULL DEFAULT '', path TEXT NOT NULL,\
             status TEXT NOT NULL CHECK(status IN ('open','complete','cancelled')),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE INDEX hall_upload_key ON hall_upload(client_key)",
            // Files of an accepted item that have not all arrived: it waits.
            "ALTER TABLE hall_cross_queue ADD COLUMN files_pending INTEGER NOT NULL DEFAULT 0",
            // Files this hall is still sending with a dispatch, and result files
            // still coming back.
            "ALTER TABLE hall_cross_outbox ADD COLUMN files_pending INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE hall_cross_outbox ADD COLUMN result_pending INTEGER NOT NULL DEFAULT 0",
        ] {
            db.execute_unprepared(s).await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for s in [
            "ALTER TABLE hall_cross_outbox DROP COLUMN result_pending",
            "ALTER TABLE hall_cross_outbox DROP COLUMN files_pending",
            "ALTER TABLE hall_cross_queue DROP COLUMN files_pending",
            "DROP TABLE hall_upload",
            "DROP TABLE hall_xfer",
        ] {
            db.execute_unprepared(s).await?;
        }
        Ok(())
    }
}
