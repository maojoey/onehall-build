// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/members/api.rs
//! Thin adapters; both transports use the same registry validation and storage.

pub mod web {
    use std::sync::Arc;

    use axum::{Extension, Json};
    use serde::Deserialize;

    use super::super::{
        hall_list_member_projects_core, hall_list_members_core, hall_register_member_core,
        hall_set_member_enabled_core, hall_update_member_core, HallMember, MemberProject,
        RegisterMemberDraft, UpdateMemberDraft,
    };
    use crate::error::HallError;
    use crate::api::AppState;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct AttachProject {
        member_id: String,
        project_id: i32,
        expected_revision: i64,
    }

    pub async fn attach_project(
        Extension(state): Extension<Arc<AppState>>, Json(p): Json<AttachProject>,
    ) -> Result<Json<HallMember>, HallError> {
        super::super::projects::attach(&state.db.conn, p.member_id, p.project_id, p.expected_revision)
            .await.map(Json).map_err(Into::into)
    }

    pub async fn project_presets(
        Extension(state): Extension<Arc<AppState>>,
    ) -> Result<Json<Vec<serde_json::Value>>, HallError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
        use onehall_store::entities::assistant::{Entity, Column};
        let rows = Entity::find().filter(Column::Enabled.eq(true)).filter(Column::DeletedAt.is_null())
            .filter(Column::AgentType.is_in(["codex", "claude_code"])).order_by_asc(Column::Name)
            .all(&state.db.conn).await.map_err(super::super::MemberError::Database)?;
        Ok(Json(rows.into_iter().map(|r| serde_json::json!({"uid":r.uid, "name":r.name, "engine":r.agent_type})).collect()))
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct RegisterParams {
        draft: RegisterMemberDraft,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct UpdateParams {
        member_id: String,
        expected_revision: i64,
        draft: UpdateMemberDraft,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct EnabledParams {
        member_id: String,
        enabled: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct PreviewParams {
        member_id: String,
        expected_revision: i64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct CheckParams {
        member_id: String,
        expected_revision: i64,
        expected_check_version: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct SaveSnapshotParams {
        member_id: String,
        expected_revision: i64,
        expected_check_version: String,
        expected_snapshot_version: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct ListSnapshotsParams {
        member_id: String,
    }

    pub async fn hall_save_member_snapshot(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<SaveSnapshotParams>,
    ) -> Result<Json<super::super::SnapshotRecord>, HallError> {
        super::super::hall_save_member_snapshot_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.expected_check_version,
            params.expected_snapshot_version,
        )
        .await
        .map(Json)
    }
    pub async fn hall_list_member_snapshots(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<ListSnapshotsParams>,
    ) -> Result<Json<Vec<super::super::SnapshotRecord>>, HallError> {
        super::super::hall_list_member_snapshots_core(&state.db.conn, params.member_id)
            .await
            .map(Json)
    }

    pub async fn hall_preview_member_execution(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<CheckParams>,
    ) -> Result<Json<super::super::MemberExecutionPreview>, HallError> {
        super::super::hall_preview_member_execution_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.expected_check_version,
        )
        .await
        .map(Json)
    }

    pub async fn hall_check_member(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<CheckParams>,
    ) -> Result<Json<super::super::MemberCheckReport>, HallError> {
        super::super::hall_check_member_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.expected_check_version,
        )
        .await
        .map(Json)
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct PreviewDraftParams {
        member_id: String,
        expected_revision: i64,
        expected_file_version: String,
        draft: serde_json::Value,
    }

    pub async fn hall_save_member_config(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<PreviewDraftParams>,
    ) -> Result<Json<super::super::MemberConfigPreview>, HallError> {
        super::super::hall_save_member_config_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.expected_file_version,
            params.draft,
        )
        .await
        .map(Json)
    }

    pub async fn hall_preview_member_config_draft(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<PreviewDraftParams>,
    ) -> Result<Json<super::super::MemberConfigDraftPreview>, HallError> {
        super::super::hall_preview_member_config_draft_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.expected_file_version,
            params.draft,
        )
        .await
        .map(Json)
    }

    pub async fn hall_preview_member_config(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<PreviewParams>,
    ) -> Result<Json<super::super::MemberConfigPreview>, HallError> {
        super::super::hall_preview_member_config_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
        )
        .await
        .map(Json)
    }

    pub async fn hall_register_member(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<RegisterParams>,
    ) -> Result<Json<HallMember>, HallError> {
        hall_register_member_core(&state.db.conn, params.draft)
            .await
            .map(Json)
    }

    pub async fn hall_list_members(
        Extension(state): Extension<Arc<AppState>>,
    ) -> Result<Json<Vec<HallMember>>, HallError> {
        hall_list_members_core(&state.db.conn).await.map(Json)
    }

    pub async fn hall_list_member_projects(
        Extension(state): Extension<Arc<AppState>>,
    ) -> Result<Json<Vec<MemberProject>>, HallError> {
        hall_list_member_projects_core(&state.db.conn)
            .await
            .map(Json)
    }

    pub async fn hall_update_member(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<UpdateParams>,
    ) -> Result<Json<HallMember>, HallError> {
        hall_update_member_core(
            &state.db.conn,
            params.member_id,
            params.expected_revision,
            params.draft,
        )
        .await
        .map(Json)
    }

    pub async fn hall_set_member_enabled(
        Extension(state): Extension<Arc<AppState>>,
        Json(params): Json<EnabledParams>,
    ) -> Result<Json<HallMember>, HallError> {
        hall_set_member_enabled_core(&state.db.conn, params.member_id, params.enabled)
            .await
            .map(Json)
    }
}
