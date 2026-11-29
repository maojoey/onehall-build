// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/team/api.rs
//! Application-user API. Model tools use TeamService with host-issued Actor;
//! these commands retain the application's existing authenticated-user boundary.
use super::mailbox;
use serde::Deserialize;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BindParams {
    pub member_id: Option<String>,
    pub expected_revision: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboxParams {
    pub member_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AckParams {
    pub member_id: String,
    pub message_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendParams {
    pub draft: mailbox::MessageDraft,
}
pub mod web {
    use super::*;
    use crate::{error::HallError, api::AppState};
    use axum::{Extension, Json};
    use std::sync::Arc;
    pub async fn hall_get_pm_binding(
        Extension(s): Extension<Arc<AppState>>,
    ) -> Result<Json<mailbox::RoleBinding>, HallError> {
        mailbox::role(&s.db.conn).await.map(Json)
    }
    pub async fn hall_bind_pm(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<BindParams>,
    ) -> Result<Json<mailbox::RoleBinding>, HallError> {
        mailbox::bind_pm(&s.db.conn, p.member_id, p.expected_revision)
            .await
            .map(Json)
    }
    pub async fn hall_read_mailbox(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<InboxParams>,
    ) -> Result<Json<Vec<mailbox::Message>>, HallError> {
        mailbox::inbox(&s.db.conn, &p.member_id).await.map(Json)
    }
    pub async fn hall_ack_message(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<AckParams>,
    ) -> Result<Json<()>, HallError> {
        mailbox::acknowledge(&s.db.conn, &p.member_id, &p.message_id)
            .await
            .map(Json)
    }
    pub async fn hall_send_message(
        Extension(s): Extension<Arc<AppState>>,
        Json(p): Json<SendParams>,
    ) -> Result<Json<mailbox::Message>, HallError> {
        mailbox::send_as_user(&s.db.conn, p.draft).await.map(Json)
    }
}
