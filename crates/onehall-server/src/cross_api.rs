//! HTTP surface of cross-hall work.
//!
//! * `POST /cross/{op}`: the owner (server bearer token).
//! * `POST /mcp-api/{op}`: a member's run, through `onehall-mcp`; the bearer
//!   is a per-run token that stops working when the run ends.
use axum::{
    extract::{Path, Request},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use onehall_core::{
    cross::{
        engine::{Engine, Outgoing},
        model::{invalid, Mode},
        store,
    },
    error::HallError,
    tasks::get_task,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
pub struct RunCtx {
    pub task_id: String,
    pub member_id: String,
    pub cwd: PathBuf,
}

/// Per-run tokens: minted at launch, valid while the run's task is live.
#[derive(Default)]
pub struct RunTokens {
    map: Mutex<HashMap<String, RunCtx>>,
}
impl RunTokens {
    pub fn mint(&self, ctx: RunCtx) -> String {
        let t = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        self.map.lock().unwrap().insert(t.clone(), ctx);
        t
    }
    fn get(&self, token: &str) -> Option<RunCtx> {
        self.map.lock().unwrap().get(token).cloned()
    }
    pub fn forget_task(&self, task: &str) {
        self.map.lock().unwrap().retain(|_, c| c.task_id != task);
    }
    pub fn tasks(&self) -> Vec<String> {
        self.map.lock().unwrap().values().map(|c| c.task_id.clone()).collect()
    }
}

pub struct Cross {
    pub hub: Arc<super::hub::Hub>,
    pub engine: Arc<Engine>,
    pub db: DatabaseConnection,
    pub tokens: Arc<RunTokens>,
    /// Where the token `onehall-mcp` has when Codeg starts it lives
    /// (`onehall codeg register` writes it, `unregister` removes it).
    pub data_dir: PathBuf,
    /// The stock Codeg beside this hall (`--codeg-url`), for "open in Codeg".
    pub codeg: Option<onehall_core::codeg::Codeg>,
    /// The task controller, for the owner's handling of interrupted runs.
    pub control: Option<Arc<onehall_core::tasks::runtime::Controller>>,
}

fn out<T: serde::Serialize>(v: T) -> Result<Json<Value>, HallError> {
    serde_json::to_value(v).map(Json).map_err(|_| HallError::io_error("Could not encode the answer"))
}
fn d(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_owned()
}
fn mode(v: &Value) -> Mode {
    if v["mode"] == "steer" {
        Mode::Steer
    } else {
        Mode::Queue
    }
}

pub fn routes(cross: Arc<Cross>, owner_token: String) -> Router {
    let token: Arc<str> = owner_token.into();
    let owner = Router::new()
        .route("/cross/{op}", post(owner_op))
        .layer(Extension(crate::release::Manager::default()))
        .layer(Extension(crate::versions::Updates::default()))
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let token = token.clone();
            async move { onehall_core::api::require_bearer(req, next, &token).await }
        }));
    let mcp = Router::new().route("/mcp-api/{op}", post(mcp_op));
    owner.merge(mcp).layer(Extension(cross))
}

async fn owner_op(
    Extension(releases): Extension<crate::release::Manager>,
    Extension(updates): Extension<crate::versions::Updates>,
    Extension(c): Extension<Arc<Cross>>,
    Path(op): Path<String>,
    Json(v): Json<Value>,
) -> Result<Json<Value>, HallError> {
    let db = &c.db;
    match op.as_str() {
        "release_plan" => out(crate::release::plan(&c, &v).await?),
        "release_start" => out(releases.start(c, v).await?),
        "release_status" => out(releases.status()),
        "release_step" => out(releases.step(c, &updates, v)?),
        "release_node" => out(releases.node(&v)?),
        "software_versions" => out(crate::versions::inventory(c.codeg.as_ref()).await),
        "acp_update_status" => out(updates.status()),
        "acp_update" => out(updates.start(c, v)?),
        "identity" => out(store::identity(db).await?),
        "set_identity" => {
            let name = d(&v, "name");
            let role = d(&v, "role");
            if store::load_link(db).await?.is_some_and(|link| link.enabled)
                && store::identity(db).await?.is_some_and(|me| {
                    me.role == "branch" && (me.name != name || me.role != role)
                })
            {
                return Err(invalid("已接入的分堂请在总堂改名"));
            }
            out(store::set_identity(db, &name, &role).await?)
        }
        "peers" => out(store::list_peers(db).await?),
        "register_peer" => {
            let (id, secret) = store::register_peer(db, &d(&v, "name")).await?;
            // The secret is shown once; only its hash is kept.
            out(json!({"hallId": id, "secret": secret}))
        }
        // Headquarters: a one-time join code for a branch (new, or a fresh
        // secret for one that exists). The branch may send work here at the
        // given tier (default `all`).
        "invite" => {
            let me = store::identity(db).await?.ok_or_else(|| invalid("Set this hall's name first"))?;
            if me.role != "hq" {
                return Err(invalid("Only a headquarters can add branches"));
            }
            let name = d(&v, "name");
            let url = onehall_core::cross::join::relay_url(&d(&v, "url"))?;
            let existing = store::list_peers(db).await?.into_iter().find(|p| p.name == name);
            let (hall_id, secret) = match existing {
                Some(p) => {
                    let secret = store::rotate_peer_secret(db, &p.hall_id).await?;
                    c.hub.kick(&p.name);
                    (p.hall_id, secret)
                }
                None => store::register_peer(db, &name).await?,
            };
            store::grant(db, &name, Some("*"), v["tier"].as_str()).await?;
            let code = onehall_core::cross::join::JoinCode { v: 1, url, hq: me.name, name, hall_id: hall_id.clone(), secret };
            out(json!({"hallId": hall_id, "code": onehall_core::cross::join::encode(&code)}))
        }
        // Branch: link to the headquarters from a join code, and let it send
        // work here at the given tier (default `all`).
        "join" => {
            let code = onehall_core::cross::join::decode(&d(&v, "code"))?;
            if store::identity(db).await?.is_some_and(|i| i.role == "hq") {
                return Err(invalid("This hall is a headquarters; a branch joins from its own hall"));
            }
            store::set_identity(db, &code.name, "branch").await?;
            store::save_link(db, &code.url, &code.hall_id, &code.secret).await?;
            store::grant(db, &code.hq, Some("*"), v["tier"].as_str()).await?;
            out(json!({"hq": code.hq, "name": code.name}))
        }
        "remove_peer" => {
            let hall_id = d(&v, "hallId");
            let name = store::list_peers(db).await?.into_iter().find(|p| p.hall_id == hall_id).map(|p| p.name);
            store::remove_peer(db, &hall_id).await?;
            if let Some(n) = name {
                c.hub.kick(&n);
            }
            out(json!({}))
        }
        "set_peer_enabled" => {
            let enabled = v["enabled"].as_bool().unwrap_or(false);
            store::set_peer_enabled(db, &d(&v, "hallId"), enabled).await?;
            if !enabled {
                // A disabled branch is cut off now, not at its next reconnect.
                if let Some(p) = store::list_peers(db).await?.iter().find(|p| p.hall_id == d(&v, "hallId")) {
                    c.hub.kick(&p.name);
                }
            }
            out(json!({}))
        }
        "link" => out(store::load_link(db).await?),
        "set_link" => {
            store::save_link(db, &d(&v, "hqUrl"), &d(&v, "hallId"), &d(&v, "secret")).await?;
            out(json!({}))
        }
        "grants" => out(store::list_grants(db).await?),
        "grant" => out(store::grant(db, &d(&v, "originHall"), v["originMember"].as_str(), v["tier"].as_str()).await?),
        "rename_peer" => {
            let old = store::list_peers(db).await?.into_iter().find(|p| p.hall_id == d(&v, "hallId"));
            store::rename_peer(db, &d(&v, "hallId"), &d(&v, "name")).await?;
            // The connection is registered under the old name; it comes back under the new one.
            if let Some(p) = old {
                c.hub.kick(&p.name);
            }
            out(json!({}))
        }
        "revoke" => out(store::revoke(db, &d(&v, "grantId"), v["expectedRevision"].as_i64().unwrap_or(0)).await?),
        "queue" => out(store::list_items(db, v["activeOnly"].as_bool().unwrap_or(false), v["limit"].as_i64().unwrap_or(100)).await?),
        "queue_move" => out(store::move_item(db, &d(&v, "itemId"), v["expectedRevision"].as_i64().unwrap_or(0), v["toIndex"].as_u64().unwrap_or(0) as usize).await?),
        "queue_edit" => out(store::edit_item(db, &d(&v, "itemId"), v["expectedRevision"].as_i64().unwrap_or(0), &d(&v, "title"), &d(&v, "body")).await?),
        "queue_pause_item" => out(store::set_item_paused(db, &d(&v, "itemId"), v["expectedRevision"].as_i64().unwrap_or(0), true).await?),
        "queue_resume_item" => out(store::set_item_paused(db, &d(&v, "itemId"), v["expectedRevision"].as_i64().unwrap_or(0), false).await?),
        "queue_cancel" => out(c.engine.owner_cancel(&d(&v, "itemId"), v["expectedRevision"].as_i64().unwrap_or(0)).await?),
        "queue_pause" => {
            store::set_queue_paused(db, true).await?;
            out(json!({}))
        }
        "queue_resume" => {
            store::set_queue_paused(db, false).await?;
            out(json!({}))
        }
        "audit" => out(store::list_audit(db, v["requestId"].as_str(), v["limit"].as_i64().unwrap_or(100)).await?),
        "dispatch" => {
            let o = Outgoing {
                origin_member: v["originMember"].as_str().filter(|s| !s.is_empty()).unwrap_or("owner").to_owned(),
                origin_session: None,
                origin_cwd: None,
                target_hall: d(&v, "targetHall"),
                target_member: d(&v, "targetMember"),
                mode: mode(&v),
                title: d(&v, "title"),
                body: d(&v, "body"),
                files: vec![],
                uploads: v["uploads"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                // Forwarding on behalf of an item carries its hop count on.
                parent_item: v["forwardOf"].as_str().map(str::to_owned),
                request_id: v["requestId"].as_str().map(str::to_owned),
            };
            out(c.engine.dispatch(o).await?)
        }
        "outbox" => out(store::list_outbox(db, v["limit"].as_i64().unwrap_or(100)).await?),
        "status" => out(c.engine.status(&d(&v, "requestId")).await?),
        "wait" => out(c.engine.wait(&d(&v, "requestId"), Duration::from_millis(v["timeoutMs"].as_u64().unwrap_or(30_000))).await?),
        "cancel_sent" => out(c.engine.cancel_sent(&d(&v, "requestId")).await?),
        "received_trace" => received_trace(&c, &v).await,
        // Where a run's agent session opens in Codeg. Never an error for a
        // Codeg that is missing or down: the answer says so in `state`.
        "origin_session_link" => {
            let id = d(&v, "sessionId");
            match &c.codeg {
                Some(codeg) => out(codeg.origin_session_link(&id).await),
                None => out(serde_json::json!({"state":"not_configured","reason":"Codeg is not configured","deepLink":null,"webPath":null})),
            }
        }
        "codeg_session" => {
            let (agent, session) = (d(&v, "agent"), d(&v, "sessionId"));
            match &c.codeg {
                Some(codeg) => out(codeg.session_link(&agent, &session).await),
                None => out(onehall_core::codeg::no_codeg_link(&agent, &session)),
            }
        }
        // Files: browser uploads (the bytes go through `/files/upload/{id}`),
        // the transfer list, and tasks created from the web console.
        "upload_create" => out(c
            .engine
            .uploads()
            .create(&d(&v, "name"), v["size"].as_u64().unwrap_or(0), &d(&v, "sha256"), &d(&v, "clientKey"))
            .await?),
        "upload_status" => out(c.engine.uploads().get(&d(&v, "uploadId")).await?.ok_or_else(|| HallError::not_found("No such upload"))?),
        "upload_complete" => out(c.engine.uploads().complete(&d(&v, "uploadId")).await.map_err(crate::files_api::chunk_error)?),
        "upload_cancel" => out(json!({"cancelled": c.engine.uploads().cancel(&d(&v, "uploadId")).await?})),
        "transfer_stats" => {
            let (resyncs, rewinds) = c.engine.xfers().stats();
            out(json!({"resyncsSent": resyncs, "rewindsDone": rewinds}))
        }
        "transfers" => out(c.engine.xfers().view(v["limit"].as_i64().unwrap_or(200)).await?),
        "task_create" => {
            let uploads: Vec<String> = v["uploads"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            let task = c.engine.create_task(&d(&v, "memberId"), &d(&v, "title"), &d(&v, "body"), &uploads).await?;
            out(json!({"taskId": task}))
        }
        // Runs a restart left interrupted whose processes could not be proven
        // gone: the member stays blocked until the owner handles them.
        "orphans" => match &c.control {
            Some(control) => out(control.orphans().await?),
            None => out(json!([])),
        },
        "resolve_orphan" => {
            let control = c.control.as_ref().ok_or_else(|| HallError::not_found("Tasks are not available here"))?;
            let task = d(&v, "taskId");
            // First look again: the processes may be gone by now, and then
            // the exit is confirmed rather than taken on the owner's word.
            let after = control.recover(task.clone()).await.ok();
            let still = after.as_ref().is_none_or(|t| t.runtimes.last().is_some_and(|r| r.stage == "needs_review"));
            if !still {
                return out(json!({"how": "confirmed_gone"}));
            }
            let detail = get_task(db, task.clone()).await?;
            let attempt = detail.attempts.last().ok_or_else(|| HallError::not_found("No run to handle"))?.attempt_id.clone();
            control
                .resolve_orphan(task, attempt, detail.task.revision, true, "released by the owner in the web console".into())
                .await?;
            out(json!({"how": "released_by_owner"}))
        }
        "halls" => out(c.engine.halls().await?),
        "members" => out(c.engine.members(v["hall"].as_str()).await?),
        _ => Err(HallError::not_found("No such operation")),
    }
}

async fn received_trace(c: &Cross, v: &Value) -> Result<Json<Value>, HallError> {
    let db = &c.db;
    let item = store::item_by_request(db, &d(v, "originHall"), &d(v, "requestId")).await?
        .ok_or_else(|| HallError::not_found("No matching received dispatch"))?;
    let mut attempts = Vec::new();
    let mut issues = Vec::new();
    if let Some(task) = &item.task_id {
        let detail = get_task(db, task.clone()).await?;
        let sessions = if detail.runtimes.iter().any(|r| r.external_session_id.is_some()) {
            match &c.codeg {
                Some(codeg) => tokio::time::timeout(Duration::from_secs(3),
                    codeg.call("list_all_conversations", json!({}))).await.ok().and_then(Result::ok),
                None => None,
            }
        } else { None };
        issues = detail.issues;
        for a in detail.attempts {
            let rt = detail.runtimes.iter().find(|r| r.attempt_id == a.attempt_id);
            let session = rt.and_then(|r| r.external_session_id.as_deref());
            let agent = rt.and_then(|r| r.agent.as_deref());
            let model = session.zip(agent).and_then(|(id, engine)| {
                sessions.as_ref()?.as_array()?.iter().find(|r| r["external_id"] == id && r["agent_type"] == engine)?["model"].as_str()
            });
            attempts.push(json!({"attemptId": a.attempt_id, "member": member_name(db, &a.member_id).await,
                "status": a.status, "session": session, "agent": agent, "sessionModel": model,
                "cancelRequestedAt": rt.and_then(|r| r.cancel_requested_at), "cancelAckAt": rt.and_then(|r| r.cancel_ack_at),
                "exitConfirmedAt": rt.and_then(|r| r.exit_confirmed_at),
                "output": detail.results.iter().find(|r| r.attempt_id == a.attempt_id).map(|r| &r.body)}));
        }
    }
    out(json!({"taskId": item.task_id, "status": item.status, "attempts": attempts, "issues": issues}))
}

async fn member_name(db: &DatabaseConnection, id: &str) -> String {
    db.query_one(Statement::from_sql_and_values(DbBackend::Sqlite, "SELECT name FROM hall_member WHERE member_id=?", vec![id.into()]))
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get::<String>("", "name").ok())
        .unwrap_or_else(|| id.to_owned())
}

async fn mcp_op(
    Extension(c): Extension<Arc<Cross>>,
    headers: axum::http::HeaderMap,
    Path(op): Path<String>,
    Json(v): Json<Value>,
) -> Result<Response, HallError> {
    let unauthorized = || Ok(axum::http::StatusCode::UNAUTHORIZED.into_response());
    let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
    else {
        return unauthorized();
    };
    let bridge = onehall_core::codeg::read_bridge_token(&c.data_dir);
    let ctx = if bridge.is_some_and(|b| onehall_core::api::constant_time_eq(token.as_bytes(), b.as_bytes())) {
        None
    } else {
        let Some(ctx) = c.tokens.get(token) else { return unauthorized() };
        // The token lives only as long as its run.
        let live = get_task(&c.db, ctx.task_id.clone())
            .await
            .map(|t| matches!(t.task.status.as_str(), "running" | "awaiting_permission"))
            .unwrap_or(false);
        if !live {
            c.tokens.forget_task(&ctx.task_id);
            return unauthorized();
        }
        Some(ctx)
    };
    let db = &c.db;
    let item = match &ctx {
        Some(ctx) => store::item_by_task(db, &ctx.task_id).await?.filter(|i| i.status == "running"),
        None => None,
    };
    let origin = match &ctx {
        Some(ctx) => member_name(db, &ctx.member_id).await,
        None => onehall_core::codeg::ORIGIN.to_owned(),
    };
    let json = match op.as_str() {
        "list_halls" => c.engine.halls().await?,
        "list_members" => c.engine.members(v["hall"].as_str()).await?,
        "dispatch" => {
            if ctx.is_none() && v["files"].as_array().is_some_and(|f| !f.is_empty()) {
                return Err(invalid("Files cannot be sent from Codeg; put the content in the body"));
            }
            let o = Outgoing {
                origin_member: origin,
                // A caller from Codeg has no working directory of its own to read files from.
                origin_session: match &ctx {
                    Some(run) => db.query_one(Statement::from_sql_and_values(DbBackend::Sqlite,
                        "SELECT r.external_session_id FROM hall_task_runtime r JOIN hall_task_attempt a USING(attempt_id) WHERE a.task_id=? AND a.member_id=? ORDER BY a.attempt_number DESC LIMIT 1",
                        vec![run.task_id.clone().into(), run.member_id.clone().into()])).await.map_err(store::storage)?
                        .and_then(|row| row.try_get::<String>("", "external_session_id").ok()),
                    None => headers.get("x-onehall-origin-session").and_then(|v| v.to_str().ok())
                        .filter(|id| onehall_core::codeg::valid_session_id(id)).map(str::to_owned),
                },
                origin_cwd: ctx.as_ref().map(|c| c.cwd.clone()),
                target_hall: d(&v, "targetHall"),
                target_member: d(&v, "targetMember"),
                mode: mode(&v),
                title: d(&v, "title"),
                body: d(&v, "body"),
                files: v["files"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                uploads: vec![],
                parent_item: item.as_ref().map(|i| i.item_id.clone()),
                request_id: v["requestId"].as_str().map(str::to_owned),
            };
            serde_json::to_value(c.engine.dispatch(o).await?).unwrap_or_default()
        }
        "status" => serde_json::to_value(own(&c, &origin, &v).await?).unwrap_or_default(),
        "wait" => {
            own(&c, &origin, &v).await?;
            let ms = v["timeoutMs"].as_u64().unwrap_or(30_000).min(50_000);
            serde_json::to_value(c.engine.wait(&d(&v, "requestId"), Duration::from_millis(ms)).await?).unwrap_or_default()
        }
        "cancel" => {
            own(&c, &origin, &v).await?;
            serde_json::to_value(c.engine.cancel_sent(&d(&v, "requestId")).await?).unwrap_or_default()
        }
        "reply" => {
            let item = item.ok_or_else(|| invalid("This run is not cross-hall work; there is nobody to reply to"))?;
            let ctx = ctx.as_ref().ok_or_else(|| invalid("Codeg has no work to reply to"))?;
            let files: Vec<String> = v["files"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            c.engine.reply(&item.item_id, &d(&v, "text"), &files, &ctx.cwd).await?;
            json!({"ok": true})
        }
        _ => return Err(HallError::not_found("No such operation")),
    };
    Ok(Json(json).into_response())
}

/// A run may only look at or stop requests its own member sent.
async fn own(c: &Cross, origin: &str, v: &Value) -> Result<store::Outbox, HallError> {
    let row = c.engine.status(&d(v, "requestId")).await?;
    if row.origin_member != origin {
        return Err(HallError::permission_denied("That request was not sent by this member"));
    }
    Ok(row)
}

/// Apply the `--hall-name` / `--role` launch flags. They only name a hall
/// that has no identity yet; a restart must not undo the name a join code gave.
pub async fn startup_identity(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    role: &str,
) -> Result<(), onehall_core::error::HallError> {
    if store::identity(db).await?.is_none() {
        store::set_identity(db, name, role).await?;
    }
    Ok(())
}
