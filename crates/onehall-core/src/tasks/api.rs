// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/api.rs
use super::{CreateTaskDraft, EditTaskDraft, TaskFilter};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateParams {
    pub draft: CreateTaskDraft,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    #[serde(default)]
    pub filter: TaskFilter,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetParams {
    pub task_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelParams {
    pub task_id: String,
    pub expected_revision: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditParams {
    pub task_id: String,
    pub expected_revision: i64,
    pub draft: EditTaskDraft,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveParams {
    pub approval: super::review::Approval,
}
pub mod web {
    use super::*;
    use crate::{error::HallError, api::AppState};
    use axum::{Extension, Json};
    use std::sync::Arc;
    pub async fn hall_create_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<CreateParams>,
    ) -> Result<Json<crate::tasks::TaskSummary>, HallError> {
        crate::tasks::create_task(&s.db.conn, p.draft)
            .await
            .map(Json)
    }
    pub async fn hall_list_tasks(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<ListParams>,
    ) -> Result<Json<Vec<crate::tasks::TaskSummary>>, HallError> {
        crate::tasks::list_tasks(&s.db.conn, p.filter)
            .await
            .map(Json)
    }
    pub async fn hall_get_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<GetParams>,
    ) -> Result<Json<crate::tasks::TaskDetail>, HallError> {
        crate::tasks::get_task(&s.db.conn, p.task_id)
            .await
            .map(Json)
    }
    pub async fn hall_edit_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<EditParams>,
    ) -> Result<Json<crate::tasks::TaskSummary>, HallError> {
        crate::tasks::edit_task(&s.db.conn, p.task_id, p.expected_revision, p.draft)
            .await
            .map(Json)
    }
    pub async fn hall_cancel_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<CancelParams>,
    ) -> Result<Json<crate::tasks::TaskSummary>, HallError> {
        crate::tasks::cancel_task(&s.db.conn, p.task_id, p.expected_revision)
            .await
            .map(Json)
    }
    pub async fn hall_review_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<GetParams>,
    ) -> Result<Json<super::super::review::LaunchReview>, HallError> {
        super::super::review::preview(&s.db.conn, &p.task_id)
            .await
            .map(Json)
    }
    pub async fn hall_approve_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<ApproveParams>,
    ) -> Result<Json<super::super::queue::QueueReceipt>, HallError> {
        super::super::review::approve(&s.db.conn, p.approval)
            .await
            .map(Json)
    }
    pub async fn hall_cancel_queued_task(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<CancelParams>,
    ) -> Result<Json<()>, HallError> {
        super::super::queue::QueueHost::new(s.db.conn.clone(), 1)?
            .cancel_queued(&p.task_id, p.expected_revision)
            .await
            .map(Json)
    }
}
