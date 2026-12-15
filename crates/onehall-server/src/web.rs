//! What a browser sees: one address, one login. `/_hall/*` is OneHall's own
//! web app and API (the rest of the path space belongs to the Codeg of the
//! branch the browser is "inside"), and a middleware sends everything else to
//! that branch's Codeg through the relay.
//!
//! Which branch is decided by a [`Selector`]: today a cookie, so the same path
//! reaches the branch's Codeg unchanged. Hosts of the form `<branch>.<domain>`
//! are the other selector; it needs wildcard DNS and a wildcard certificate,
//! so it is only switched on with `--branch-domain`.
use crate::{
    gateway::{request_headers, Gateway, Headers, Reply, LOCAL},
    hub::Hub,
    session::{cookie_value, set_cookie, LoginError, Sessions, BRANCH_COOKIE, SESSION_COOKIE, SESSION_MAX_AGE},
};
use axum::{
    body::Body,
    extract::{ws::Message, ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Request, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use onehall_core::cross::store;
use sea_orm::DatabaseConnection;
use serde_json::{json, Value};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

pub const PREFIX: &str = "/_hall";
const MAX_BODY: usize = 32 * 1024 * 1024;
const HANDOFF_PATH: &str = "/_hall/auth/handoff";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// The `onehall_branch` cookie names the branch.
    Cookie,
    /// `<branch>.<base>` in the `Host` header (wildcard DNS and certificate).
    Subdomain { base: String },
    /// Explicit existing browser hosts -> stable registered hall IDs. @local
    /// means the headquarters. A rename never changes an open tab's backend.
    Hosts { halls: std::collections::BTreeMap<String, String> },
}

impl Selector {
    fn mapped_host(&self, headers: &HeaderMap) -> Option<&str> {
        let Self::Hosts { halls } = self else { return None };
        let host = host_name(headers)?;
        halls.get(&host).map(String::as_str)
    }

    pub fn branch(&self, headers: &HeaderMap) -> Option<String> {
        match self {
            Self::Cookie => {
                let raw = cookie_value(headers, BRANCH_COOKIE)?;
                urlencoding::decode(&raw).ok().map(|s| s.into_owned()).filter(|s| !s.is_empty())
            }
            Self::Subdomain { base } => {
                let host = headers.get(header::HOST)?.to_str().ok()?.split(':').next()?.to_ascii_lowercase();
                let name = host.strip_suffix(&format!(".{}", base.to_ascii_lowercase()))?;
                (!name.is_empty() && !name.contains('.')).then(|| name.to_owned())
            }
            Self::Hosts { .. } => self.mapped_host(headers).map(str::to_owned)
                .or_else(|| Self::Cookie.branch(headers)),
        }
    }
    /// The cookie domain a login needs so sibling hosts share it.
    fn cookie_domain(&self) -> Option<String> {
        match self {
            Self::Cookie | Self::Hosts { .. } => None,
            Self::Subdomain { base } => Some(format!(".{base}")),
        }
    }
}

fn host_name(headers: &HeaderMap) -> Option<String> {
    Some(headers.get(header::HOST)?.to_str().ok()?.split(':').next()?.to_ascii_lowercase())
}

pub struct WebState {
    pub sessions: Sessions,
    pub token: String,
    pub gateway: Arc<Gateway>,
    pub hub: Arc<Hub>,
    pub db: DatabaseConnection,
    pub selector: Selector,
    pub browser_handoff: bool,
    pub local_sign_in: bool,
    pub web_dir: Option<PathBuf>,
}

fn secure(h: &HeaderMap) -> bool {
    h.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

impl WebState {
    pub fn signed_in(&self, h: &HeaderMap) -> bool {
        cookie_value(h, SESSION_COOKIE).is_some_and(|id| self.sessions.valid(&id))
    }

    async fn codeg_branch(&self, h: &HeaderMap) -> Option<String> {
        let selected = self.selector.branch(h)?;
        if self.selector.mapped_host(h).is_some() && selected != LOCAL {
            store::list_peers(&self.db).await.ok()?.into_iter()
                .find(|p| p.enabled && p.hall_id == selected).map(|p| crate::gateway::hall_key(&p.hall_id))
        } else { Some(selected) }
    }
}

pub fn browser_hosts(file: &std::path::Path) -> Result<Selector, &'static str> {
    let bytes = std::fs::read(file).map_err(|_| "cannot read browser hosts file")?;
    let halls: std::collections::BTreeMap<String, String> = serde_json::from_slice(&bytes).map_err(|_| "browser hosts must be a JSON object of hostnames to registered hall IDs")?;
    if halls.is_empty() || halls.iter().any(|(host, id)| {
        host.is_empty() || host != &host.to_ascii_lowercase() || host.starts_with('.') || host.ends_with('.')
            || host.split('.').any(|part| part.is_empty() || part.starts_with('-') || part.ends_with('-'))
            || !host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.') || id.trim().is_empty()
    }) { return Err("invalid browser hostname or registered hall ID"); }
    if halls.values().filter(|id| id.as_str() == LOCAL).count() != 1 {
        return Err("browser hosts must name exactly one @local headquarters entry");
    }
    Ok(Selector::Hosts { halls })
}

fn browser_origin(host: &str, headers: &HeaderMap) -> String {
    let port = headers.get(header::HOST).and_then(|h| h.to_str().ok()).and_then(|h| h.split_once(':'))
        .and_then(|(_, port)| port.parse::<u16>().ok()).map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}://{host}{port}", if secure(headers) { "https" } else { "http" })
}

/// A browser page of another site must not act with this cookie: when the
/// request names an origin, it must be the host it was sent to.
pub fn same_origin(h: &HeaderMap) -> bool {
    let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let host = h
        .get("x-forwarded-host")
        .or_else(|| h.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    origin.split_once("://").is_some_and(|(_, o)| o.eq_ignore_ascii_case(host))
}

fn json_reply(status: StatusCode, v: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}
fn no(status: StatusCode, msg: &str) -> Response {
    json_reply(status, json!({ "error": msg }))
}
fn with_cookies(mut r: Response, cookies: &[String]) -> Response {
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(c) {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    r
}

fn reply_to_response(r: Reply, no_store: bool) -> Response {
    let mut res = Response::new(Body::from(r.body));
    *res.status_mut() = StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (k, v) in r.headers {
        if let (Ok(k), Ok(v)) = (header::HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
            res.headers_mut().insert(k, v);
        }
    }
    if no_store {
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

pub fn routes(st: Arc<WebState>) -> Router {
    let guarded = Router::new()
        .route("/_hall/auth/me", get(me))
        .route("/_hall/gateway/identity", get(codeg_identity))
        .route("/_hall/gateway/identity.js", get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], crate::web_identity::SCRIPT) }))
        .route("/_hall/gateway/identity.css", get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], crate::web_identity::STYLE) }))
        .route("/_hall/gateway/primary_assistant", post(primary_assistant))
        .route("/_hall/gateway/branches", get(branches))
        .route("/_hall/gateway/open", post(open))
        .route("/_hall/gateway/leave", post(leave))
        .route("/_hall/api/{*rest}", post(own_api))
        .route("/_hall/cross/{*rest}", post(own_cross))
        .route("/_hall/b/{branch}/api/{*rest}", post(branch_api))
        .route("/_hall/b/{branch}/cross/{*rest}", post(branch_cross))
        .route("/_hall/files/{*rest}", axum::routing::any(own_files))
        .route("/_hall/b/{branch}/files/{*rest}", axum::routing::any(branch_files))
        .route_layer(axum::middleware::from_fn_with_state(st.clone(), require_session));
    Router::new()
        .route("/_hall/version", get(|| async { json_reply(StatusCode::OK, json!({ "version": env!("CARGO_PKG_VERSION") })) }))
        .route("/_hall/auth/login_info", get(local_login_info))
        .route("/_hall/auth/login_info/{branch_id}", get(branch_login_info))
        .route("/_hall/auth/login", post(login))
        .route("/_hall/auth/logout", post(logout))
        .route(HANDOFF_PATH, get(handoff_page).post(handoff_login).layer(DefaultBodyLimit::max(1024)))
        .merge(guarded)
        .route("/_hall", get(|| async { Redirect::permanent("/_hall/") }))
        .route("/_hall/", get(spa_index))
        .route("/_hall/b/{branch}", get(spa_index))
        .route("/_hall/b/{branch}/", get(spa_index))
        .route("/_hall/{*path}", get(spa_file))
        .route("/", get(|| async { Redirect::temporary("/_hall/") }))
        .with_state(st)
}

async fn require_session(State(st): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    if !st.signed_in(req.headers()) {
        if st.local_sign_in && direct_browser_session(&req) {
            let session = st.sessions.create();
            return with_cookies(next.run(req).await, &[set_cookie(SESSION_COOKIE, &session, SESSION_MAX_AGE, false, None)]);
        }
        return no(StatusCode::UNAUTHORIZED, "请先登录");
    }
    // Reads are safe from other sites; anything that changes state is not.
    if req.method() != Method::GET && req.method() != Method::HEAD && !same_origin(req.headers()) {
        return no(StatusCode::FORBIDDEN, "跨站请求被拒绝");
    }
    next.run(req).await
}

fn direct_browser_session(req: &Request) -> bool {
    if req.method() != Method::GET || req.uri().path() != "/_hall/auth/me"
        || !req.extensions().get::<ConnectInfo<SocketAddr>>().is_some_and(|peer| peer.0.ip().is_loopback()) {
        return false;
    }
    let headers = req.headers();
    if headers.get("sec-fetch-site").is_none_or(|site| site != "same-origin")
        || ["forwarded", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "x-forwarded-port", "x-real-ip", "via"]
            .iter().any(|name| headers.contains_key(*name)) {
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse::<axum::http::uri::Authority>().ok()) else { return false; };
    matches!(host.host(), "127.0.0.1" | "[::1]" | "localhost")
        && headers.get(header::ORIGIN).is_none_or(|origin| origin.to_str().is_ok_and(|origin| origin == format!("http://{host}")))
}

// ------------------------------------------------------------------- login

fn login_info(name: &str, hall_id: &str, local: bool) -> Response {
    json_reply(StatusCode::OK, json!({ "name": name, "number": display_number(hall_id, local) }))
}

fn display_number(hall_id: &str, local: bool) -> Option<String> {
    let numbers: std::collections::HashMap<String, String> = std::env::var("ONEHALL_DISPLAY_NUMBERS")
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    numbers.get(hall_id).or_else(|| if local { numbers.get("self") } else { None }).cloned()
}

async fn selected_identity(st: &WebState, branch: &str, headers: &HeaderMap) -> Option<Value> {
    let local = branch == LOCAL;
    let (id, name, online) = if local {
        let me = store::identity(&st.db).await.ok()??;
        (me.hall_id, me.name, st.gateway.has_codeg())
    } else {
        let peer = store::list_peers(&st.db).await.ok()?.into_iter().find(|p| p.enabled && match branch.strip_prefix(crate::gateway::HALL_ID_PREFIX) {
            Some(id) => p.hall_id == id,
            None => p.name == branch,
        })?;
        let online = st.hub.connected_id(&peer.hall_id);
        (peer.hall_id, peer.name, online)
    };
    let management = match &st.selector {
        Selector::Subdomain { base } => format!("{}://{base}/_hall/", if secure(headers) { "https" } else { "http" }),
        Selector::Hosts { halls } if st.selector.mapped_host(headers).is_some() => halls.iter().find(|(_, id)| id.as_str() == LOCAL)
            .map(|(host, _)| format!("{}/_hall/", browser_origin(host, headers)))?,
        Selector::Cookie | Selector::Hosts { .. } => "/_hall/".into(),
    };
    Some(json!({ "hallId": id, "name": name, "number": display_number(&id, local), "online": online,
        "isolated": matches!(st.selector, Selector::Subdomain { .. }) || st.selector.mapped_host(headers).is_some(), "managementUrl": management }))
}

async fn codeg_identity(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let branch = match st.codeg_branch(&headers).await {
        Some(branch) => branch,
        None if matches!(st.selector, Selector::Cookie) && st.selector.branch(&headers).is_none() => LOCAL.into(),
        None => return no(StatusCode::NOT_FOUND, "当前地址未绑定可用机器"),
    };
    match selected_identity(&st, &branch, &headers).await {
        Some(value) => json_reply(StatusCode::OK, value),
        None => no(StatusCode::NOT_FOUND, "无法核实当前机器，请返回总堂"),
    }
}

async fn local_login_info(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if let Some(branch) = st.codeg_branch(&headers).await {
        if let Some(identity) = selected_identity(&st, &branch, &headers).await {
            return json_reply(StatusCode::OK, json!({ "name": identity["name"], "number": identity["number"] }));
        }
    }
    match store::identity(&st.db).await {
        Ok(Some(me)) => login_info(&me.name, &me.hall_id, true),
        Ok(None) => no(StatusCode::NOT_FOUND, "尚未登记本堂"),
        Err(_) => no(StatusCode::INTERNAL_SERVER_ERROR, "暂时无法读取本堂"),
    }
}

async fn branch_login_info(State(st): State<Arc<WebState>>, Path(branch_id): Path<String>) -> Response {
    match store::list_peers(&st.db).await {
        Ok(peers) => match peers.into_iter().find(|p| p.enabled && p.hall_id == branch_id) {
            Some(peer) => login_info(&peer.name, &peer.hall_id, false),
            None => no(StatusCode::NOT_FOUND, "分堂不存在或已停用"),
        },
        Err(_) => no(StatusCode::INTERNAL_SERVER_ERROR, "暂时无法读取分堂目录"),
    }
}

async fn login(State(st): State<Arc<WebState>>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if !same_origin(&headers) {
        return no(StatusCode::FORBIDDEN, "跨站请求被拒绝");
    }
    let given = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["password"].as_str().map(str::to_owned)).unwrap_or_default();
    match st.sessions.login(&given, &st.token) {
        Ok(id) => with_cookies(
            json_reply(StatusCode::OK, json!({ "ok": true })),
            &[set_cookie(SESSION_COOKIE, &id, SESSION_MAX_AGE, secure(&headers), st.selector.cookie_domain().as_deref())],
        ),
        Err(LoginError::Wrong) => no(StatusCode::UNAUTHORIZED, "口令不对"),
        Err(LoginError::Throttled) => no(StatusCode::TOO_MANY_REQUESTS, "试得太频繁，请一分钟后再试"),
    }
}

async fn logout(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if !same_origin(&headers) {
        return no(StatusCode::FORBIDDEN, "跨站请求被拒绝");
    }
    if let Some(id) = cookie_value(&headers, SESSION_COOKIE) {
        st.sessions.logout(&id);
    }
    let d = st.selector.cookie_domain();
    with_cookies(
        json_reply(StatusCode::OK, json!({ "ok": true })),
        &[set_cookie(SESSION_COOKIE, "", 0, secure(&headers), d.as_deref()), set_cookie(BRANCH_COOKIE, "", 0, secure(&headers), d.as_deref())],
    )
}

fn handoff_host(st: &WebState, headers: &HeaderMap) -> Option<String> {
    if !st.browser_handoff || !secure(headers) {
        return None;
    }
    st.selector.mapped_host(headers)?;
    host_name(headers)
}

async fn handoff_page(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let Selector::Hosts { halls } = &st.selector else {
        return no(StatusCode::NOT_FOUND, "这个地址没有快速登录入口");
    };
    let Some((hq, _)) = halls.iter().find(|(_, id)| id.as_str() == LOCAL)
        .filter(|_| handoff_host(&st, &headers).is_some()) else {
        return no(StatusCode::NOT_FOUND, "这个地址没有快速登录入口");
    };
    let management = format!("{}/_hall/", browser_origin(hq, &headers));
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let page = include_str!("../../../web/gateway/handoff.html")
        .replace("__ONEHALL_MANAGEMENT_URL__", &management)
        .replace("__ONEHALL_HANDOFF_NONCE__", &nonce);
    let csp = format!("default-src 'none'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; script-src 'nonce-{nonce}'");
    ([
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, &csp),
    ], Html(page)).into_response()
}

async fn handoff_login(State(st): State<Arc<WebState>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let invalid = || no(StatusCode::FORBIDDEN, "这次跳转已失效，请返回总堂重新打开");
    let Some(host) = handoff_host(&st, &headers) else { return invalid(); };
    let expected = browser_origin(&host, &headers);
    if !headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).is_some_and(|origin| origin.eq_ignore_ascii_case(&expected)) {
        return invalid();
    }
    let Some(ticket) = body["ticket"].as_str().filter(|ticket| ticket.len() == 32) else { return invalid(); };
    let Some(session) = st.sessions.consume_handoff(ticket, &host) else { return invalid(); };
    if st.codeg_branch(&headers).await.is_none() {
        return invalid();
    }
    with_cookies(
        (StatusCode::NO_CONTENT, [
            (header::CACHE_CONTROL.as_str(), "no-store"),
            (header::REFERRER_POLICY.as_str(), "no-referrer"),
            ("x-onehall-handoff", "1"),
        ]).into_response(),
        &[set_cookie(SESSION_COOKIE, &session, SESSION_MAX_AGE, true, None)],
    )
}

async fn me(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let me = store::identity(&st.db).await.ok().flatten();
    json_reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "hall": me.as_ref().map(|m| json!({ "name": m.name, "role": m.role })),
            "branch": st.selector.branch(&headers),
        }),
    )
}

// ---------------------------------------------------------------- branches

async fn branches(State(st): State<Arc<WebState>>) -> Response {
    let online = st.hub.connected();
    let me = store::identity(&st.db).await.ok().flatten();
    let peers = store::list_peers(&st.db).await.unwrap_or_default();
    json_reply(
        StatusCode::OK,
        json!({
            "self": me.as_ref().map(|m| json!({ "name": m.name, "role": m.role })),
            // This hall's own Codeg can be entered too (`--codeg-url`).
            "localCodeg": st.gateway.has_codeg(),
            "branches": peers.iter().map(|p| json!({
                "hallId": p.hall_id, "name": p.name, "enabled": p.enabled,
                "online": online.contains(&p.name),
            })).collect::<Vec<_>>(),
        }),
    )
}

async fn registered(st: &WebState, name: &str) -> bool {
    store::list_peers(&st.db).await.map(|p| p.iter().any(|p| p.enabled && p.name == name)).unwrap_or(false)
}

#[derive(serde::Deserialize)]
struct PrimaryAssistantQuery {
    branch: Option<String>,
}

async fn primary_assistant(State(st): State<Arc<WebState>>, Json(query): Json<PrimaryAssistantQuery>) -> Response {
    let path = "/api/personal_agent_bots";
    let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    let response = match query.branch {
        Some(branch) => {
            if !registered(&st, &branch).await {
                return no(StatusCode::NOT_FOUND, "没有这个分堂");
            }
            st.gateway.http_to_branch(&branch, "codeg", "POST", path, headers, b"{}").await
        }
        None => st.gateway.serve_codeg("POST", path, &headers, b"{}".to_vec()).await,
    };
    if response.status != 200 {
        return no(StatusCode::BAD_GATEWAY, "无法读取本机 Codeg 助手名册");
    }
    #[derive(serde::Deserialize)]
    struct Assistant { kind: String, name: String }
    let Ok(rows) = serde_json::from_slice::<Vec<Assistant>>(&response.body) else {
        return no(StatusCode::BAD_GATEWAY, "Codeg 助手名册格式异常");
    };
    let mut primary = rows.iter().filter(|row| row.kind == "primary");
    let name = primary.next().map(|row| &row.name);
    if primary.next().is_some() {
        return no(StatusCode::BAD_GATEWAY, "Codeg 主助手身份不唯一");
    }
    json_reply(StatusCode::OK, json!({ "name": name }))
}

/// Enter a branch's Codeg: checked once, then the cookie decides.
async fn open(State(st): State<Arc<WebState>>, headers: HeaderMap, Json(v): Json<Value>) -> Response {
    let branch = v["branch"].as_str().unwrap_or("").to_owned();
    let local = branch == LOCAL;
    if local && !st.gateway.has_codeg() {
        return no(StatusCode::BAD_GATEWAY, "这个堂没有配置 Codeg");
    }
    if !local && !registered(&st, &branch).await {
        return no(StatusCode::NOT_FOUND, "没有这个分堂");
    }
    if let Some(halls) = match &st.selector {
        Selector::Hosts { halls } if st.selector.mapped_host(&headers).is_some() => Some(halls),
        _ => None,
    } {
        let id = if local { LOCAL.to_owned() } else {
            match store::list_peers(&st.db).await.ok().and_then(|p| p.into_iter().find(|p| p.enabled && p.name == branch)) {
                Some(peer) => peer.hall_id,
                None => return no(StatusCode::NOT_FOUND, "没有这个分堂"),
            }
        };
        let Some((host, _)) = halls.iter().find(|(_, target)| **target == id) else {
            return no(StatusCode::CONFLICT, "这台机器尚未配置独立网页入口");
        };
        let origin = browser_origin(host, &headers);
        if handoff_host(&st, &headers).is_some_and(|source| source != *host) {
            let ticket = cookie_value(&headers, SESSION_COOKIE).and_then(|session| st.sessions.issue_handoff(session, host));
            return match ticket {
                Some(ticket) => json_reply(StatusCode::OK, json!({ "ok": true, "url": format!("{origin}{HANDOFF_PATH}#{ticket}") })),
                None => no(StatusCode::SERVICE_UNAVAILABLE, "暂时无法生成跳转，请稍后重试"),
            };
        }
        // The public site may reserve `/` as the landing page for the hall.
        return json_reply(StatusCode::OK, json!({ "ok": true, "url": format!("{origin}/workspace") }));
    }
    let probe = codeg_http(&st, &branch, "GET", "/", Headers::new(), &[]).await;
    if probe.status >= 500 {
        return no(StatusCode::BAD_GATEWAY, &String::from_utf8_lossy(&probe.body));
    }
    let c = set_cookie(BRANCH_COOKIE, &urlencoding::encode(&branch), SESSION_MAX_AGE, secure(&headers), st.selector.cookie_domain().as_deref());
    with_cookies(json_reply(StatusCode::OK, json!({ "ok": true, "url": "/" })), &[c])
}

async fn leave(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    with_cookies(
        json_reply(StatusCode::OK, json!({ "ok": true, "url": "/_hall/" })),
        &[set_cookie(BRANCH_COOKIE, "", 0, secure(&headers), st.selector.cookie_domain().as_deref())],
    )
}

// ----------------------------------------------------- the OneHall API calls

fn with_query(base: &str, rest: &str, uri: &axum::http::Uri) -> String {
    match uri.query() {
        Some(q) => format!("{base}{rest}?{q}"),
        None => format!("{base}{rest}"),
    }
}

async fn own(st: &WebState, base: &str, rest: &str, uri: &axum::http::Uri, headers: &HeaderMap, body: axum::body::Bytes) -> Response {
    let r = st.gateway.serve_local("POST", &with_query(base, rest, uri), &request_headers(headers), body.to_vec()).await;
    reply_to_response(r, true)
}
async fn own_api(State(st): State<Arc<WebState>>, Path(rest): Path<String>, uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    own(&st, "/api/", &rest, &uri, &headers, body).await
}
async fn own_cross(State(st): State<Arc<WebState>>, Path(rest): Path<String>, uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    own(&st, "/cross/", &rest, &uri, &headers, body).await
}
async fn via(st: &WebState, branch: &str, base: &str, rest: &str, uri: &axum::http::Uri, headers: &HeaderMap, body: axum::body::Bytes) -> Response {
    if !registered(st, branch).await {
        return no(StatusCode::NOT_FOUND, "没有这个分堂");
    }
    let r = st.gateway.http_to_branch(branch, "hall", "POST", &with_query(base, rest, uri), request_headers(headers), &body).await;
    reply_to_response(r, true)
}
async fn branch_api(State(st): State<Arc<WebState>>, Path((branch, rest)): Path<(String, String)>, uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    via(&st, &branch, "/api/", &rest, &uri, &headers, body).await
}
async fn branch_cross(State(st): State<Arc<WebState>>, Path((branch, rest)): Path<(String, String)>, uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    via(&st, &branch, "/cross/", &rest, &uri, &headers, body).await
}

/// Every header of a request, for the streaming path to pick from.
fn all_headers(h: &HeaderMap) -> Headers {
    h.iter().filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))).collect()
}
/// Files: bodies stream both ways, never held whole.
async fn own_files(State(st): State<Arc<WebState>>, Path(rest): Path<String>, method: Method, uri: axum::http::Uri, headers: HeaderMap, body: Body) -> Response {
    st.gateway.local_stream(method.as_str(), &with_query("/files/", &rest, &uri), &all_headers(&headers), body).await
}
async fn branch_files(State(st): State<Arc<WebState>>, Path((branch, rest)): Path<(String, String)>, method: Method, uri: axum::http::Uri, headers: HeaderMap, body: Body) -> Response {
    if !registered(&st, &branch).await {
        return no(StatusCode::NOT_FOUND, "没有这个分堂");
    }
    let path = with_query("/files/", &rest, &uri);
    if !matches!(method.as_str(), "GET" | "HEAD" | "PUT" | "POST" | "DELETE") || path.contains("..") {
        return no(StatusCode::FORBIDDEN, "not allowed");
    }
    st.gateway.stream_to_branch(&branch, method.as_str(), &path, all_headers(&headers), body).await
}

// -------------------------------------------------------- the Codeg of a branch

fn reserved(path: &str) -> bool {
    if path == crate::maintenance::PATH { return true; }
    path == PREFIX || path.starts_with("/_hall/") || path == "/relay/ws" || path.starts_with("/mcp-api/")
}

/// One request to the chosen Codeg: this hall's own, or a branch's through its link.
async fn codeg_http(st: &WebState, branch: &str, method: &str, path: &str, headers: Headers, body: &[u8]) -> Reply {
    if branch == LOCAL {
        st.gateway.serve_codeg(method, path, &headers, body.to_vec()).await
    } else {
        st.gateway.http_to_branch(branch, "codeg", method, path, headers, body).await
    }
}

/// Everything outside OneHall's own paths belongs to the Codeg of the chosen
/// branch, when a signed-in browser has chosen one.
pub async fn codeg_gate(State(st): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    if reserved(req.uri().path()) {
        return next.run(req).await;
    }
    if !st.signed_in(req.headers()) {
        let document = req.method() == Method::GET && !req.headers().contains_key(header::UPGRADE)
            && (req.uri().path() == "/" || req.uri().path() == "/workspace" || req.headers().get(header::ACCEPT).and_then(|h| h.to_str().ok()).is_some_and(|h| h.contains("text/html")));
        if document && st.selector.branch(req.headers()).is_some() {
            let path = req.uri().path_and_query().map(|u| u.as_str()).unwrap_or("/");
            return Redirect::temporary(&format!("/_hall/?returnTo={}", urlencoding::encode(path))).into_response();
        }
        return next.run(req).await;
    }
    let Some(branch) = st.codeg_branch(req.headers()).await else {
        return next.run(req).await;
    };
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD && !same_origin(req.headers()) {
        return no(StatusCode::FORBIDDEN, "跨站请求被拒绝");
    }
    let path = req.uri().path_and_query().map(|p| p.as_str().to_owned()).unwrap_or_else(|| "/".into());
    let wants_ws = req.headers().get(header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if wants_ws {
        // A page of another site may open a socket with this cookie.
        if !same_origin(req.headers()) {
            return no(StatusCode::FORBIDDEN, "跨站请求被拒绝");
        }
        let offered: Vec<String> = req
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        let (mut parts, _) = req.into_parts();
        let Ok(ws) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
            return no(StatusCode::BAD_REQUEST, "bad websocket request");
        };
        return ws_proxy(st, branch, path, offered, ws).await;
    }
    let context_headers = req.headers().clone();
    let mut headers = request_headers(req.headers());
    let document = req.headers().get("sec-fetch-dest").and_then(|h| h.to_str().ok()) == Some("document")
        || req.headers().get(header::ACCEPT).and_then(|h| h.to_str().ok()).is_some_and(|h| h.contains("text/html"));
    if document {
        // A cached pre-upgrade Codeg document has no identity layer. Force its
        // full body rather than letting a 304 reuse that unlabelled document.
        headers.retain(|(k, _)| !["if-none-match", "if-modified-since", "range"].contains(&k.as_str()));
    }
    let Ok(body) = axum::body::to_bytes(req.into_body(), MAX_BODY).await else {
        return no(StatusCode::PAYLOAD_TOO_LARGE, "too large");
    };
    let mut r = codeg_http(&st, &branch, method.as_str(), &path, headers, &body).await;
    // HTML only: leave all JSON, assets, uploads and socket frames untouched.
    if method == Method::GET && r.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("text/html")) {
        if let Some(identity) = selected_identity(&st, &branch, &context_headers).await {
            r = crate::web_identity::decorate(r, &identity);
        } else {
            return no(StatusCode::SERVICE_UNAVAILABLE, "当前机器身份无法核实，请返回总堂");
        }
    }
    reply_to_response(r, false)
}

async fn ws_proxy(st: Arc<WebState>, branch: String, path: String, offered: Vec<String>, ws: WebSocketUpgrade) -> Response {
    // Never forward a token the browser might have offered; the branch adds its own.
    let offered: Vec<String> = offered.into_iter().filter(|p| !p.starts_with(crate::gateway::CODEG_TOKEN_PROTOCOL)).collect();
    if branch == LOCAL {
        return local_ws_proxy(st, path, offered, ws).await;
    }
    let (id, mut rx, protocol) = match st.gateway.ws_to_branch(&branch, &path, offered).await {
        Ok(opened) => opened,
        Err(reason) => return no(StatusCode::BAD_GATEWAY, &reason),
    };
    let ws = if protocol.is_empty() { ws } else { ws.protocols([protocol]) };
    ws.max_message_size(MAX_BODY).on_upgrade(move |socket| async move {
        use crate::gateway::WsEvent;
        let (mut sink, mut stream) = socket.split();
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(WsEvent::Data { binary: false, data }) => {
                        if sink.send(Message::Text(String::from_utf8_lossy(&data).into_owned().into())).await.is_err() { break }
                    }
                    Some(WsEvent::Data { binary: true, data }) => {
                        if sink.send(Message::Binary(data.into())).await.is_err() { break }
                    }
                    _ => break,
                },
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => st.gateway.ws_send(&branch, &id, false, t.as_bytes()).await,
                    Some(Ok(Message::Binary(b))) => st.gateway.ws_send(&branch, &id, true, &b).await,
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        st.gateway.ws_close_to_branch(&branch, &id).await;
        let _ = sink.close().await;
    })
}

/// The socket of this hall's own Codeg: no relay, the same token handling.
async fn local_ws_proxy(st: Arc<WebState>, path: String, offered: Vec<String>, ws: WebSocketUpgrade) -> Response {
    use tokio_tungstenite::tungstenite::Message as M;
    let (upstream, chosen) = match st.gateway.connect_codeg_ws(&path, &offered).await {
        Ok(opened) => opened,
        Err(reason) => return no(StatusCode::BAD_GATEWAY, &reason),
    };
    let ws = if chosen.is_empty() { ws } else { ws.protocols([chosen]) };
    ws.max_message_size(MAX_BODY).on_upgrade(move |socket| async move {
        let (mut sink, mut stream) = socket.split();
        let (mut up_sink, mut up_stream) = upstream.split();
        loop {
            tokio::select! {
                msg = up_stream.next() => match msg {
                    Some(Ok(M::Text(t))) => if sink.send(Message::Text(t.as_str().to_owned().into())).await.is_err() { break },
                    Some(Ok(M::Binary(b))) => if sink.send(Message::Binary(b)).await.is_err() { break },
                    Some(Ok(M::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                },
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => if up_sink.send(M::Text(t.as_str().to_owned().into())).await.is_err() { break },
                    Some(Ok(Message::Binary(b))) => if up_sink.send(M::Binary(b)).await.is_err() { break },
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        let _ = up_sink.close().await;
        let _ = sink.close().await;
    })
}

// --------------------------------------------------------------- the web app

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn file_reply(dir: &std::path::Path, rel: &str) -> Response {
    let clean = rel.trim_start_matches('/');
    if clean.split('/').any(|c| c == ".." || c.contains('\\')) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut path = dir.join(clean);
    let mut served = clean.to_owned();
    if clean.is_empty() || path.is_dir() {
        served = "index.html".into();
        path = dir.join("index.html");
    }
    // A path that is not a file and has no extension is a page of the app.
    if !path.is_file() && !served.contains('.') {
        served = "index.html".into();
        path = dir.join("index.html");
    }
    match std::fs::read(&path) {
        Ok(bytes) => {
            // Built files carry a hash in their name; the page itself does not.
            let cache = if served.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
            ([(header::CONTENT_TYPE, content_type(&served)), (header::CACHE_CONTROL, cache)], bytes).into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, "未找到网页文件；先运行 pnpm build（见 web/）").into_response(),
    }
}

async fn spa_index(State(st): State<Arc<WebState>>) -> Response {
    match &st.web_dir {
        Some(d) => file_reply(d, ""),
        None => (StatusCode::NOT_FOUND, "网页文件没有配置（--web-dir）").into_response(),
    }
}
async fn spa_file(State(st): State<Arc<WebState>>, Path(path): Path<String>) -> Response {
    match &st.web_dir {
        Some(d) => file_reply(d, &path),
        None => (StatusCode::NOT_FOUND, "网页文件没有配置（--web-dir）").into_response(),
    }
}
