//! A preset a member can be bound to: engine, options and instructions.
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "assistant")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    #[sea_orm(column_type = "Text", unique)]
    pub uid: String,
    #[sea_orm(column_type = "Text")]
    pub name: String,
    #[sea_orm(column_type = "Text")]
    pub description: String,
    /// `codex` or `claude_code`.
    #[sea_orm(column_type = "Text")]
    pub agent_type: String,
    /// JSON `{mode_id?, config_values}`.
    #[sea_orm(column_type = "Text")]
    pub agent_options: String,
    /// JSON option list the selection was made against.
    #[sea_orm(column_type = "Text")]
    pub label_snapshot: String,
    #[sea_orm(column_type = "Text")]
    pub instructions: String,
    pub enabled: bool,
    pub sort_order: i32,
    pub revision: i64,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub deleted_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
