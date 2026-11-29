// 来源：feat/hall 62e8bdb4c src-tauri/src/db/service/app_metadata_service.rs (get/upsert/delete only)
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue::NotSet, ColumnTrait, EntityTrait, QueryFilter, Set};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::entities::app_metadata;
use crate::StoreError;

pub async fn upsert_value<C: ConnectionTrait>(
    conn: &C,
    key: &str,
    value: &str,
) -> Result<(), StoreError> {
    let now = Utc::now();

    app_metadata::Entity::insert(app_metadata::ActiveModel {
        id: NotSet,
        key: Set(key.to_string()),
        value: Set(value.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: NotSet,
    })
    .on_conflict(
        OnConflict::column(app_metadata::Column::Key)
            .update_columns([app_metadata::Column::Value, app_metadata::Column::UpdatedAt])
            .to_owned(),
    )
    .exec(conn)
    .await?;

    Ok(())
}

pub async fn get_value(conn: &DatabaseConnection, key: &str) -> Result<Option<String>, StoreError> {
    get_value_conn(conn, key).await
}

/// Remove `key`; a key that is not there is not an error.
pub async fn delete_value(conn: &DatabaseConnection, key: &str) -> Result<(), StoreError> {
    app_metadata::Entity::delete_many()
        .filter(app_metadata::Column::Key.eq(key))
        .exec(conn)
        .await?;
    Ok(())
}

/// Generic-over-connection variant of [`get_value`] so callers can read a value
/// inside a transaction (`&DatabaseTransaction`) and compose it with a write.
pub async fn get_value_conn<C: ConnectionTrait>(
    conn: &C,
    key: &str,
) -> Result<Option<String>, StoreError> {
    let model = app_metadata::Entity::find()
        .filter(app_metadata::Column::Key.eq(key))
        .filter(app_metadata::Column::DeletedAt.is_null())
        .one(conn)
        .await?;
    Ok(model.map(|m| m.value))
}
