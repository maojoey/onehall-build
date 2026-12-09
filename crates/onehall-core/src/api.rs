//! The JSON command surface of the domain: `POST /<command>` with a JSON
//! body, the same shape Codeg's web API had (`POST /api/hall_*`). Handlers are
//! thin: each deserializes its params and calls a `*_core` function.
//!
//! onehall-server (P3+) nests [`router`] under `/api` behind its own
//! authentication; [`require_bearer`] is the minimal bearer check used until
//! then and by the tests.
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use onehall_store::Database;

use crate::error::HallError;

/// What a handler can reach. Grows as the server takes over (P3–P5).
pub struct AppState {
    pub db: Database,
    pub data_dir: PathBuf,
    /// File exchange; `None` keeps exchange closed. The server opens it with
    /// [`crate::exchange::service::open_default`]; tests leave it closed so
    /// no directory appears under the data dir.
    pub exchange: Option<crate::exchange::Exchange>,
    /// Runs team tasks; `None` leaves `/hall_team_control` out (tests, and a
    /// server started without an execution layer).
    pub control: Option<Arc<crate::tasks::runtime::Controller>>,
}

impl AppState {
    pub fn new(db: Database, data_dir: PathBuf) -> Self {
        Self {
            db,
            data_dir,
            exchange: None,
            control: None,
        }
    }
    pub fn with_control(mut self, control: Option<Arc<crate::tasks::runtime::Controller>>) -> Self {
        self.control = control;
        self
    }
    pub fn with_exchange(mut self, exchange: Option<crate::exchange::Exchange>) -> Self {
        self.exchange = exchange;
        self
    }
}

impl IntoResponse for HallError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

/// Every domain command, unauthenticated. Nest it behind authentication.
pub fn router(state: Arc<AppState>) -> Router {
    use crate::members::api::web as members;
    use crate::tasks::api::web as tasks;
    use crate::team::api::web as team;
    let control = state.control.clone();
    let mut router = Router::new()
        .route("/hall_create_task", post(tasks::hall_create_task))
        .route("/hall_list_tasks", post(tasks::hall_list_tasks))
        .route("/hall_get_task", post(tasks::hall_get_task))
        .route("/hall_edit_task", post(tasks::hall_edit_task))
        .route("/hall_cancel_task", post(tasks::hall_cancel_task))
        .route("/hall_review_task", post(tasks::hall_review_task))
        .route("/hall_approve_task", post(tasks::hall_approve_task))
        .route("/hall_cancel_queued_task", post(tasks::hall_cancel_queued_task))
        .route("/hall_get_pm_binding", post(team::hall_get_pm_binding))
        .route("/hall_bind_pm", post(team::hall_bind_pm))
        .route("/hall_read_mailbox", post(team::hall_read_mailbox))
        .route("/hall_ack_message", post(team::hall_ack_message))
        .route("/hall_send_message", post(team::hall_send_message))
        .route("/hall_register_member", post(members::hall_register_member))
        .route("/hall_list_members", post(members::hall_list_members))
        .route("/hall_update_member", post(members::hall_update_member))
        .route("/hall_set_member_enabled", post(members::hall_set_member_enabled))
        .route("/hall_attach_member_project", post(members::attach_project))
        .route("/hall_project_presets", post(members::project_presets))
        .route("/hall_list_member_projects", post(members::hall_list_member_projects))
        .route("/hall_save_member_snapshot", post(members::hall_save_member_snapshot))
        .route("/hall_list_member_snapshots", post(members::hall_list_member_snapshots))
        .route("/hall_preview_member_execution", post(members::hall_preview_member_execution))
        .route("/hall_check_member", post(members::hall_check_member))
        .route("/hall_save_member_config", post(members::hall_save_member_config))
        .route(
            "/hall_preview_member_config_draft",
            post(members::hall_preview_member_config_draft),
        )
        .route("/hall_preview_member_config", post(members::hall_preview_member_config))
        .merge(crate::branches::api::routes(
            state.db.conn.clone(),
            state.exchange.clone(),
        ))
        .merge(crate::exchange::api::routes(
            state.db.conn.clone(),
            state.exchange.clone(),
        ))
        ;
    if let Some(control) = control {
        router = router.merge(
            Router::new()
                .route("/hall_team_control", post(crate::tasks::runtime::control_api::web))
                .layer(axum::Extension(control)),
        );
    }
    router.layer(axum::Extension(state))
}

/// `/api` + [`router`] behind a bearer token. An empty token admits no one.
pub fn authenticated(state: Arc<AppState>, token: String) -> Router {
    let token: Arc<str> = token.into();
    Router::new().nest(
        "/api",
        router(state).layer(middleware::from_fn(move |req: Request, next: Next| {
            let token = token.clone();
            async move { require_bearer(req, next, &token).await }
        })),
    )
}

/// Reject a request without `Authorization: Bearer <token>` (401).
pub async fn require_bearer(req: Request, next: Next, token: &str) -> Response {
    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(given) if !token.is_empty() && constant_time_eq(given.as_bytes(), token.as_bytes()) => {
            next.run(req).await
        }
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(crate) const TEST_TOKEN: &str = "hall-registry-test-only";

    /// In-process server over [`authenticated`], token [`TEST_TOKEN`].
    pub(crate) fn server(db: Database, dir: &std::path::Path) -> axum_test::TestServer {
        let state = Arc::new(AppState::new(db, dir.to_path_buf()));
        axum_test::TestServer::new(authenticated(state, TEST_TOKEN.to_owned()))
            .expect("in-process router")
    }
}
