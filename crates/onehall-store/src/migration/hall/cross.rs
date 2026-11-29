//! P4 (standalone only): hall identity, the cross-hall link, direction grants,
//! the persistent inbound queue, the sender's outbox and the audit trail.
use sea_orm_migration::prelude::*;

pub struct Migration;
impl MigrationName for Migration {
    fn name(&self) -> &str {
        "onehall_m20261201_000001_cross"
    }
}

const STATUSES: &str = "'queued','paused','running','done','failed','cancelled','stopped_by_sender','interrupted','timed_out','steered'";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let statements = [
            // This hall's own identity. `queue_paused` holds the whole inbound queue.
            "CREATE TABLE hall_cross_identity (\
             id INTEGER PRIMARY KEY CHECK(id=1), hall_id TEXT NOT NULL, name TEXT NOT NULL,\
             role TEXT NOT NULL CHECK(role IN ('hq','branch')),\
             queue_paused INTEGER NOT NULL DEFAULT 0 CHECK(queue_paused IN (0,1)),\
             created_at TEXT NOT NULL)"
                .to_owned(),
            // Headquarters: the branches it accepts a link from. Only a hash of the secret.
            "CREATE TABLE hall_cross_peer (\
             hall_id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL UNIQUE,\
             credential_hash TEXT NOT NULL, enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             created_at TEXT NOT NULL)"
                .to_owned(),
            // A branch: where headquarters is and the secret it was given.
            "CREATE TABLE hall_cross_link (\
             id INTEGER PRIMARY KEY CHECK(id=1), hq_url TEXT NOT NULL, hall_id TEXT NOT NULL,\
             secret TEXT NOT NULL, enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             updated_at TEXT NOT NULL)"
                .to_owned(),
            // Set at the receiver. One row per direction (origin hall, origin member or '*').
            "CREATE TABLE hall_cross_grant (\
             grant_id TEXT PRIMARY KEY NOT NULL, origin_hall TEXT NOT NULL,\
             origin_member TEXT NOT NULL DEFAULT '*',\
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),\
             revision INTEGER NOT NULL CHECK(revision > 0),\
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL, revoked_at TEXT,\
             UNIQUE(origin_hall, origin_member))"
                .to_owned(),
            format!(
                "CREATE TABLE hall_cross_queue (\
                 item_id TEXT PRIMARY KEY NOT NULL, origin_hall TEXT NOT NULL,\
                 origin_member TEXT NOT NULL, request_id TEXT NOT NULL,\
                 hops INTEGER NOT NULL CHECK(hops >= 0),\
                 mode TEXT NOT NULL CHECK(mode IN ('queue','steer')),\
                 target_member TEXT, title TEXT NOT NULL, body TEXT NOT NULL,\
                 files TEXT NOT NULL DEFAULT '[]', parent_item TEXT,\
                 position INTEGER NOT NULL,\
                 status TEXT NOT NULL CHECK(status IN ({STATUSES})),\
                 revision INTEGER NOT NULL CHECK(revision > 0),\
                 task_id TEXT, result TEXT NOT NULL DEFAULT '',\
                 result_files TEXT NOT NULL DEFAULT '[]',\
                 update_acked INTEGER NOT NULL DEFAULT 1 CHECK(update_acked IN (0,1)),\
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL, finished_at TEXT,\
                 UNIQUE(origin_hall, request_id))"
            ),
            "CREATE INDEX hall_cross_queue_order ON hall_cross_queue(status, position)".to_owned(),
            format!(
                "CREATE TABLE hall_cross_outbox (\
                 request_id TEXT PRIMARY KEY NOT NULL, origin_member TEXT NOT NULL,\
                 target_hall TEXT NOT NULL, target_member TEXT,\
                 mode TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,\
                 files TEXT NOT NULL DEFAULT '[]', hops INTEGER NOT NULL, parent_item TEXT,\
                 status TEXT NOT NULL CHECK(status IN ('sending','denied',{STATUSES})),\
                 reason TEXT NOT NULL DEFAULT '', result TEXT NOT NULL DEFAULT '',\
                 result_files TEXT NOT NULL DEFAULT '[]',\
                 cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK(cancel_requested IN (0,1)),\
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL)"
            ),
            // Append-only: every cross-hall decision, accepted or refused.
            "CREATE TABLE hall_cross_audit (\
             audit_id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL,\
             direction TEXT NOT NULL CHECK(direction IN ('in','out','local','admin')),\
             event TEXT NOT NULL, origin_hall TEXT NOT NULL DEFAULT '',\
             origin_member TEXT NOT NULL DEFAULT '', target_hall TEXT NOT NULL DEFAULT '',\
             target_member TEXT NOT NULL DEFAULT '', request_id TEXT NOT NULL DEFAULT '',\
             hops INTEGER NOT NULL DEFAULT 0, decision TEXT NOT NULL,\
             reason TEXT NOT NULL DEFAULT '')"
                .to_owned(),
            "CREATE INDEX hall_cross_audit_source ON hall_cross_audit(origin_hall, origin_member, at)"
                .to_owned(),
        ];
        for s in statements {
            db.execute_unprepared(&s).await?;
        }
        Ok(())
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for t in [
            "hall_cross_audit",
            "hall_cross_outbox",
            "hall_cross_queue",
            "hall_cross_grant",
            "hall_cross_link",
            "hall_cross_peer",
            "hall_cross_identity",
        ] {
            db.execute_unprepared(&format!("DROP TABLE {t}")).await?;
        }
        Ok(())
    }
}
