//! The four tables 0.40.x hall code read from Codeg, now owned by OneHall.
//! Same names and the columns hall code uses, so moved SQL and the legacy
//! import work unchanged. Codeg-only UI columns (folder colours, groups, tabs,
//! assistant avatars) are left out.
use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        // Sorts before the first moved hall migration (…20261020_000001…).
        "onehall_m20261020_000000_host_tables"
    }
}

const UP: &[&str] = &[
    "CREATE TABLE app_metadata(\
     id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,\
     key TEXT NOT NULL UNIQUE,\
     value TEXT NOT NULL,\
     created_at TEXT NOT NULL,\
     updated_at TEXT NOT NULL,\
     deleted_at TEXT)",
    // Projects: root folders a member can be bound to.
    "CREATE TABLE folder(\
     id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,\
     name TEXT NOT NULL,\
     path TEXT NOT NULL UNIQUE,\
     alias TEXT,\
     parent_id INTEGER,\
     kind TEXT NOT NULL DEFAULT 'regular',\
     is_open BOOLEAN NOT NULL DEFAULT 1,\
     sort_order INTEGER NOT NULL DEFAULT 0,\
     created_at TEXT NOT NULL,\
     updated_at TEXT NOT NULL,\
     deleted_at TEXT)",
    // Presets a member can be bound to (Codeg called them assistants).
    "CREATE TABLE assistant(\
     id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,\
     uid TEXT NOT NULL UNIQUE,\
     name TEXT NOT NULL,\
     description TEXT NOT NULL DEFAULT '',\
     agent_type TEXT NOT NULL,\
     agent_options TEXT NOT NULL DEFAULT '{}',\
     label_snapshot TEXT NOT NULL DEFAULT '{}',\
     instructions TEXT NOT NULL DEFAULT '',\
     enabled BOOLEAN NOT NULL DEFAULT 1,\
     sort_order INTEGER NOT NULL DEFAULT 0,\
     revision BIGINT NOT NULL DEFAULT 1,\
     created_at TEXT NOT NULL,\
     updated_at TEXT NOT NULL,\
     deleted_at TEXT)",
    // Remote halls this host connects to (headquarters, branches, peers).
    "CREATE TABLE remote_workspace_connection(\
     id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,\
     name TEXT NOT NULL,\
     base_url TEXT NOT NULL,\
     token TEXT NOT NULL,\
     headers TEXT NOT NULL DEFAULT '[]',\
     sort_order INTEGER NOT NULL DEFAULT 0,\
     created_at TEXT NOT NULL,\
     updated_at TEXT NOT NULL)",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for sql in UP {
            db.execute_unprepared(sql).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for table in ["remote_workspace_connection", "assistant", "folder", "app_metadata"] {
            db.execute_unprepared(&format!("DROP TABLE {table}")).await?;
        }
        Ok(())
    }
}
