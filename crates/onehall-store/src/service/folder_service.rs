//! Projects (`folder` rows). A trimmed version of Codeg's folder service
//! (feat/hall 62e8bdb4c `src-tauri/src/db/service/folder_service.rs`): no
//! open/closed state, colours, groups or tabs.
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::NotSet, ColumnTrait, ConnectionTrait, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, Set,
};

use crate::entities::folder::{self, FolderKind};
use crate::StoreError;

/// Add (or revive) the project at `path`.
pub async fn add_folder<C: ConnectionTrait>(
    conn: &C,
    path: &str,
) -> Result<folder::Model, StoreError> {
    upsert(conn, path, None, true).await
}

/// Like [`add_folder`] but records `parent_id` (a worktree under a root).
pub async fn add_folder_with_parent<C: ConnectionTrait>(
    conn: &C,
    path: &str,
    parent_id: Option<i32>,
) -> Result<folder::Model, StoreError> {
    upsert(conn, path, Some(parent_id), true).await
}

/// Get (or create) the row for `path`; a live row is left as it is.
pub async fn ensure_folder_for_path<C: ConnectionTrait>(
    conn: &C,
    path: &str,
) -> Result<folder::Model, StoreError> {
    upsert(conn, path, None, false).await
}

/// Mark a project deleted; members bound to it keep the soft reference.
pub async fn soft_delete_folder<C: ConnectionTrait>(
    conn: &C,
    folder_id: i32,
) -> Result<(), StoreError> {
    let row = folder::Entity::find_by_id(folder_id)
        .one(conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("folder {folder_id}")))?;
    let mut active = row.into_active_model();
    let now = Utc::now();
    active.deleted_at = Set(Some(now));
    active.updated_at = Set(now);
    active.update(conn).await?;
    Ok(())
}

async fn upsert<C: ConnectionTrait>(
    conn: &C,
    path: &str,
    parent: Option<Option<i32>>,
    touch_live: bool,
) -> Result<folder::Model, StoreError> {
    let now = Utc::now();
    let name = std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());
    let existing = folder::Entity::find()
        .filter(folder::Column::Path.eq(path))
        .one(conn)
        .await?;
    if let Some(row) = existing {
        if !touch_live && row.deleted_at.is_none() {
            return Ok(row);
        }
        let mut active = row.into_active_model();
        active.name = Set(name);
        active.updated_at = Set(now);
        active.deleted_at = Set(None);
        if let Some(parent_id) = parent {
            active.parent_id = Set(parent_id);
        }
        return Ok(active.update(conn).await?);
    }
    let next_order = folder::Entity::find()
        .order_by_desc(folder::Column::SortOrder)
        .one(conn)
        .await?
        .map_or(0, |row| row.sort_order + 1);
    Ok(folder::ActiveModel {
        id: NotSet,
        name: Set(name),
        path: Set(path.to_owned()),
        alias: Set(None),
        parent_id: Set(parent.flatten()),
        kind: Set(FolderKind::Regular),
        is_open: Set(true),
        sort_order: Set(next_order),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
    }
    .insert(conn)
    .await?)
}
