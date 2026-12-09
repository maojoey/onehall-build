// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/members/projects.rs
//! Project bindings are metadata, not permission grants or execution cwd.

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use serde::Serialize;

use super::{invalid, MemberError};
use crate::error::HallError;
use onehall_store::entities::folder::{self, FolderKind};

#[derive(Debug, Serialize)]
pub struct MemberProject {
    pub id: i32,
    pub name: String,
    pub alias: Option<String>,
    pub path: String,
}

fn live_projects() -> sea_orm::Select<folder::Entity> {
    folder::Entity::find()
        .filter(folder::Column::DeletedAt.is_null())
        .filter(folder::Column::ParentId.is_null())
        .filter(folder::Column::Kind.eq(FolderKind::Regular))
}

pub(super) async fn validate_project(
    db: &DatabaseConnection,
    project_id: Option<i32>,
) -> Result<(), MemberError> {
    if let Some(id) = project_id {
        if id < 1
            || live_projects()
                .filter(folder::Column::Id.eq(id))
                .one(db)
                .await?
                .is_none()
        {
            return Err(invalid(
                "Project must be an existing regular root folder on this backend",
            ));
        }
    }
    Ok(())
}

pub async fn hall_list_member_projects_core(
    db: &DatabaseConnection,
) -> Result<Vec<MemberProject>, HallError> {
    live_projects()
        .order_by_asc(folder::Column::SortOrder)
        .order_by_asc(folder::Column::Id)
        .all(db)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|row| MemberProject {
                    id: row.id,
                    name: row.name,
                    alias: row.alias,
                    path: row.path,
                })
                .collect()
        })
        .map_err(|error| MemberError::Database(error).into())
}

/// Attaching from the canvas cannot reassign a member or refresh its preset.
pub(super) async fn attach(db: &DatabaseConnection, member_id: String, project_id: i32, revision: i64)
    -> Result<super::HallMember, MemberError> {
    use super::entity::{Entity, Column};
    use sea_orm::{TransactionTrait, sea_query::Expr};
    validate_project(db, Some(project_id)).await?;
    let tx = db.begin().await?;
    Entity::update_many().filter(Column::MemberId.eq(&member_id)).filter(Column::Revision.eq(revision))
        .filter(Column::ProjectId.is_null())
        .col_expr(Column::ProjectId, Expr::value(project_id))
        .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
        .col_expr(Column::UpdatedAt, Expr::value(chrono::Utc::now())).exec(&tx).await?;
    let row = Entity::find_by_id(member_id).one(&tx).await?.ok_or(MemberError::NotFound)?;
    if row.project_id != Some(project_id) { return Err(MemberError::RevisionConflict); }
    tx.commit().await?;
    Ok(row)
}
