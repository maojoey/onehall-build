//! Endpoints a branch calls on headquarters to take queued work and answer it.
//! Authenticated by the branch's pull credential, separate from web sessions.
use super::pull::{self, VerifiedBranch};
use crate::app_error::AppCommandError;
use axum::{
    extract::{DefaultBodyLimit, Extension, Request},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

/// Longest a receive waits for work before answering "nothing yet".
pub const MAX_WAIT_SECONDS: u64 = 25;
const POLL_MILLIS: u64 = 1000;
/// Branches hold a request open while idle, so this is wider than other wires.
const MAX_OPEN_REQUESTS: usize = 64;

struct Runtime {
    db: DatabaseConnection,
    requests: Arc<Semaphore>,
}

pub fn routes(db: DatabaseConnection) -> Router {
    Router::new()
        .route("/hall-dispatch/v3/receive", post(receive))
        .route("/hall-dispatch/v3/reply", post(reply))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn(authorize))
        .layer(Extension(Arc::new(Runtime {
            db,
            requests: Arc::new(Semaphore::new(MAX_OPEN_REQUESTS)),
        })))
}

async fn authorize(
    Extension(runtime): Extension<Arc<Runtime>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Ok(_permit) = runtime.requests.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    if request.headers().get_all(AUTHORIZATION).iter().count() != 1 {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let credentials = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() < 128)
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|v| v.split_once('.'));
    let Some((branch, secret)) = credentials else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(verified) = pull::authenticate(&runtime.db, branch, secret).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(Arc::new(verified));
    // The permit stays held for the whole request, long poll included.
    next.run(request).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receive {
    receiver_id: String,
    #[serde(default)]
    wait_seconds: u64,
}

async fn receive(
    Extension(runtime): Extension<Arc<Runtime>>,
    Extension(branch): Extension<Arc<VerifiedBranch>>,
    Json(request): Json<Receive>,
) -> Result<Json<serde_json::Value>, AppCommandError> {
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(request.wait_seconds.min(MAX_WAIT_SECONDS));
    loop {
        if let Some(claim) = pull::claim(&runtime.db, &branch, &request.receiver_id).await? {
            return Ok(Json(serde_json::json!({ "item": claim })));
        }
        if tokio::time::Instant::now() + Duration::from_millis(POLL_MILLIS) > deadline {
            return Ok(Json(serde_json::json!({ "item": null })));
        }
        tokio::time::sleep(Duration::from_millis(POLL_MILLIS)).await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Reply {
    item_id: String,
    delivery_token: String,
    result: serde_json::Value,
    #[serde(default)]
    is_error: bool,
}

async fn reply(
    Extension(runtime): Extension<Arc<Runtime>>,
    Extension(branch): Extension<Arc<VerifiedBranch>>,
    Json(request): Json<Reply>,
) -> Result<Json<pull::ItemView>, AppCommandError> {
    pull::reply(
        &runtime.db,
        &branch,
        &request.item_id,
        &request.delivery_token,
        &request.result,
        request.is_error,
    )
    .await
    .map(Json)
}
