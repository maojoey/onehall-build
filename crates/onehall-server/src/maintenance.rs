//! A local updater reserves a quiet point only after staging a verified package.
//! Its OS file lock keeps the reservation alive across the subsequent stop.
use axum::{
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use onehall_core::{cross::store, tasks::runtime::Controller};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde::Deserialize;
use serde_json::json;
use std::{fs::{File, TryLockError}, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::sync::{RwLock, RwLockReadGuard};

pub const PATH: &str = "/_onehall/update";

pub struct Maintenance {
    pub(crate) reserved: Arc<RwLock<bool>>,
    lock: PathBuf,
}

impl Maintenance {
    pub fn new(lock: PathBuf) -> Self { Self { reserved: Arc::new(RwLock::new(false)), lock } }

    fn updater_holds_lock(&self) -> std::io::Result<bool> {
        let f = match File::options().read(true).write(true).open(&self.lock) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match f.try_lock() {
            Ok(()) => Ok(false), // dropping f releases the probe lock
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub async fn activity(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let current = self.reserved.try_read().ok()?;
        if !*current { return Some(current); }
        if self.updater_holds_lock().unwrap_or(true) { return None; }
        drop(current);
        {
            let mut reserved = self.reserved.write().await;
            if !self.updater_holds_lock().unwrap_or(true) { *reserved = false; }
        }
        let current = self.reserved.try_read().ok()?;
        if *current { None } else { Some(current) }
    }
}

pub async fn gate(State(state): State<Arc<Maintenance>>, req: Request, next: Next) -> Response {
    if matches!(req.uri().path(), "/cross/release_step" | "/cross/release_status" | "/cross/release_node") {
        return next.run(req).await;
    }
    let Some(_activity) = state.activity().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "OneHall is restarting for an update").into_response();
    };
    next.run(req).await
}

struct Owner {
    maintenance: Arc<Maintenance>,
    db: DatabaseConnection,
    control: Arc<Controller>,
    hub: Arc<crate::hub::Hub>,
}

pub fn routes(maintenance: Arc<Maintenance>, db: DatabaseConnection, control: Arc<Controller>, hub: Arc<crate::hub::Hub>, token: String) -> Router {
    Router::new().route(PATH, post(update))
        .with_state(Arc::new(Owner { maintenance, db, control, hub }))
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let token = token.clone();
            async move {
                let local = req.extensions().get::<ConnectInfo<SocketAddr>>().is_some_and(|peer| peer.0.ip().is_loopback());
                let forwarded = ["forwarded", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"].iter().any(|key| req.headers().contains_key(*key));
                if !local || forwarded { return StatusCode::NOT_FOUND.into_response(); }
                onehall_core::api::require_bearer(req, next, &token).await
            }
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest { reserve: Option<String> }

async fn update(State(owner): State<Arc<Owner>>, Json(request): Json<UpdateRequest>) -> Response {
    if !store::identity(&owner.db).await.is_ok_and(|i| i.is_some_and(|i| i.role == "branch")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(version) = request.reserve else {
        return Json(json!({ "headquartersVersion": owner.hub.probe_hq_version().await })).into_response();
    };
    let Ok(mut reserved) = owner.maintenance.reserved.try_write() else { return StatusCode::CONFLICT.into_response() };
    if owner.hub.hq_version().await.as_deref() != Some(&version)
        || !owner.maintenance.updater_holds_lock().unwrap_or(false)
        || !owner.control.idle_for_update().await
    {
        return StatusCode::CONFLICT.into_response();
    }
    // The in-memory state includes launches in progress. Check the durable
    // queues as well, including old boots that need operator review.
    let busy = owner.db.query_one(Statement::from_string(DbBackend::Sqlite,
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM hall_task WHERE status IN ('queued','running','awaiting_permission','cancel_requested')) \
         OR EXISTS (SELECT 1 FROM hall_cross_queue WHERE status IN ('queued','running')) \
         OR EXISTS (SELECT 1 FROM hall_xfer WHERE status='active' AND datetime(updated_at) >= datetime('now', '-1 minute'))"))
        .await.map(|row| row.is_some()).unwrap_or(true);
    if busy || !owner.control.orphans().await.is_ok_and(|ids| ids.is_empty())
        || owner.hub.probe_hq_version().await.as_deref() != Some(&version)
        || !owner.maintenance.updater_holds_lock().unwrap_or(false)
    {
        return StatusCode::CONFLICT.into_response();
    }
    *reserved = true;
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_reserved_upgrade_blocks_new_activity_until_its_process_releases_the_os_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.lock");
        let f = File::create(&path).unwrap();
        let m = Maintenance::new(path);
        assert!(m.activity().await.is_some());
        f.try_lock().unwrap();
        *m.reserved.write().await = true;
        assert!(m.activity().await.is_none());
        drop(f);
        assert!(m.activity().await.is_some());
        assert!(!*m.reserved.read().await);
    }
}
