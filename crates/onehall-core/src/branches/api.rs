// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/api.rs
use super::{
    model::{HallBranchSummary, RegisterBranchInput},
    service,
};
use crate::error::HallError;
use crate::exchange::Exchange;
use axum::{
    extract::Extension,
    http::header,
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegisterRequest {
    input: RegisterBranchInput,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BranchRequest {
    branch_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnabledRequest {
    branch_id: String,
    enabled: bool,
    expected_revision: i64,
}

/// Mounted only inside the existing authenticated API router.
pub fn routes(db: DatabaseConnection, exchange: Option<Exchange>) -> Router {
    Router::new()
        .route("/hall_list_branches", post(list))
        .route("/hall_dispatch_control", post(dispatch_control))
        .route("/hall_register_branch", post(register))
        .route("/hall_set_branch_enabled", post(set_enabled))
        .route("/hall_probe_branch", post(probe))
        .route("/hall_create_pull_credential", post(create_pull_credential))
        .route("/hall_peer_status", post(peer_status))
        .route("/hall_peer_enable", post(peer_enable))
        .route("/hall_peer_allow_session", post(peer_allow_session))
        .layer(Extension(db))
        .layer(Extension(exchange))
}
async fn list(
    Extension(db): Extension<DatabaseConnection>,
) -> Result<Json<Vec<HallBranchSummary>>, HallError> {
    service::list(&db).await.map(Json)
}
async fn register(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<RegisterRequest>,
) -> Result<Json<HallBranchSummary>, HallError> {
    service::register(&db, p.input).await.map(Json)
}
async fn set_enabled(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<EnabledRequest>,
) -> Result<Json<HallBranchSummary>, HallError> {
    service::set_enabled(&db, &p.branch_id, p.enabled, p.expected_revision)
        .await
        .map(Json)
}
async fn probe(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<BranchRequest>,
) -> Result<Json<HallBranchSummary>, HallError> {
    service::probe(&db, &p.branch_id).await.map(Json)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeerEnableRequest {
    enabled: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeerSessionRequest {
    conversation_id: i32,
    allowed: bool,
}
/// The owner's desktop asks for a branch's pull credential and writes it
/// straight to a file; any earlier credential of that branch stops working.
async fn create_pull_credential(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<BranchRequest>,
) -> Result<impl IntoResponse, HallError> {
    let c = super::pull::create_credential(&db, &p.branch_id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"version":1,"branchId":c.branch_id,"secret":c.secret})),
    ))
}
async fn peer_status(
    Extension(db): Extension<DatabaseConnection>,
) -> Result<Json<Value>, HallError> {
    crate::peer::status(&db).await.map(Json)
}
async fn peer_enable(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<PeerEnableRequest>,
) -> Result<Json<Value>, HallError> {
    crate::peer::set_enabled(&db, p.enabled).await.map(Json)
}
async fn peer_allow_session(
    Extension(db): Extension<DatabaseConnection>,
    Json(p): Json<PeerSessionRequest>,
) -> Result<Json<Value>, HallError> {
    crate::peer::allow_session(&db, p.conversation_id, p.allowed)
        .await
        .map(Json)
}


#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DispatchRequest {
    List {},
    Create { draft: super::dispatch::Draft },
    Sync { dispatch_id: String },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchPayload {
    request: DispatchRequest,
}
async fn control(
    db: &DatabaseConnection,
    exchange: Option<&Exchange>,
    request: DispatchRequest,
) -> Result<serde_json::Value, HallError> {
    let value = match request {
        DispatchRequest::List {} => serde_json::to_value(super::dispatch::list(db).await?),
        DispatchRequest::Create { draft } => {
            serde_json::to_value(super::dispatch::create_with_exchange(db, exchange, draft).await?)
        }
        DispatchRequest::Sync { dispatch_id } => {
            serde_json::to_value(super::delivery::sync_with(db, exchange, &dispatch_id).await?)
        }
    };
    value.map_err(|_| HallError::io_error("Dispatch response is unavailable"))
}
async fn dispatch_control(
    Extension(db): Extension<DatabaseConnection>,
    Extension(exchange): Extension<Option<Exchange>>,
    Json(payload): Json<DispatchPayload>,
) -> Result<Json<serde_json::Value>, HallError> {
    control(&db, exchange.as_ref(), payload.request)
        .await
        .map(Json)
}
