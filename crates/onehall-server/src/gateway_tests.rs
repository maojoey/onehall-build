//! The gateway end to end, on loopback sockets: a headquarters with a login,
//! a branch dialled in over the relay, and a fake Codeg beside the branch.
use crate::{
    gateway::{Codeg, Gateway},
    hub::{relay_ws, Hub},
    session::Sessions,
    web::{self, Selector, WebState},
};
use axum::{
    extract::{ws::Message, Request, WebSocketUpgrade},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use onehall_core::cross::store;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as M};

const HQ_TOKEN: &str = "hq-password";
const BRANCH_TOKEN: &str = "branch-owner-token";
const CODEG_TOKEN: &str = "codeg-secret-token";

// ---------------------------------------------------------------- fake codeg

#[derive(Default)]
struct Seen {
    /// The `Sec-WebSocket-Protocol` the fake received on `/ws`.
    ws_protocols: Mutex<Vec<String>>,
    cookies: Mutex<Vec<String>>,
}

fn token_ok(h: &HeaderMap) -> bool {
    h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {CODEG_TOKEN}"))
}

async fn fake_codeg(seen: Arc<Seen>) -> String {
    let base = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = base.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let b = base_url.clone();
    let app = Router::new()
        .route(
            "/",
            get(|h: HeaderMap, Extension(seen): Extension<Arc<Seen>>| async move {
                if let Some(c) = h.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
                    seen.cookies.lock().unwrap().push(c.to_owned());
                }
                if !token_ok(&h) {
                    return (StatusCode::UNAUTHORIZED, "no token").into_response();
                }
                if h.contains_key(header::IF_NONE_MATCH) || h.contains_key(header::IF_MODIFIED_SINCE) {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                ([(header::SET_COOKIE, "evil=1; Path=/"), (header::CONTENT_TYPE, "text/html")], "<h1>codeg home</h1>").into_response()
            }),
        )
        .route(
            "/workspace",
            get(|| async {
                ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], r#"<!doctype html><html><head><title>Project A - Codeg</title><style>body{font:16px system-ui}main{height:100vh;box-sizing:border-box;display:flex;flex-direction:column;padding:20px;gap:16px}textarea{flex:1}footer{padding:10px;border:1px solid #aaa}@media(prefers-color-scheme:dark){body{background:#151515;color:#eee}textarea{background:#252525;color:#eee}}</style></head><body><main class="h-screen"><h1>Codeg gateway test</h1><button onclick="history.pushState(null,'','/workspace?project=B');document.title='Project B - Codeg'">Switch project</button><textarea aria-label="Draft"></textarea><footer>Bottom controls remain visible</footer></main></body></html>"#)
            }),
        )
        .route(
            "/redir",
            get(move || {
                let b = b.clone();
                async move { (StatusCode::FOUND, [(header::LOCATION, format!("{b}/landing"))]).into_response() }
            }),
        )
        .route("/api/personal_agent_bots", post(|h: HeaderMap| async move {
            if !token_ok(&h) { return StatusCode::UNAUTHORIZED.into_response(); }
            axum::Json(json!([
                {"kind":"worker","name":"备用"},
                {"kind":"primary","name":"主助手","persona":"private"}
            ])).into_response()
        }))
        .route(
            "/api/echo",
            post(|h: HeaderMap, body: String| async move {
                if !token_ok(&h) {
                    return (StatusCode::UNAUTHORIZED, "no token").into_response();
                }
                Json(json!({ "echo": body, "authorized": true })).into_response()
            }),
        )
        .route(
            "/ws",
            get(|h: HeaderMap, Extension(seen): Extension<Arc<Seen>>, ws: WebSocketUpgrade| async move {
                let offered = h.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                seen.ws_protocols.lock().unwrap().push(offered.clone());
                let want = format!("codeg-token.{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CODEG_TOKEN));
                if !offered.split(',').any(|p| p.trim() == want) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                ws.protocols(["codeg-events"]).on_upgrade(|mut s| async move {
                    while let Some(Ok(m)) = s.next().await {
                        match m {
                            Message::Text(t) => {
                                let _ = s.send(Message::Text(format!("echo:{}", t.as_str()).into())).await;
                            }
                            Message::Binary(b) => {
                                let _ = s.send(Message::Binary(b)).await;
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                })
            }),
        )
        .layer(Extension(seen));
    tokio::spawn(async move { axum::serve(base, app).await.unwrap() });
    base_url
}

// ------------------------------------------------------------ halls and web

/// A hall's own API, with its own bearer: what `authenticated` stands for.
fn own_router(name: &'static str, token: &'static str) -> Router {
    Router::new()
        .route("/api/ping", post(move |body: String| async move { Json(json!({ "hall": name, "got": body })) }))
        .route("/cross/ping", post(move || async move { Json(json!({ "hall": name })) }))
        // Byte streams: a sink that hashes what it is sent as it comes, and a
        // source that makes `n` bytes without ever holding them.
        .route(
            "/files/sink",
            axum::routing::put(|body: axum::body::Body| async move {
                use sha2::{Digest, Sha256};
                let mut hash = Sha256::new();
                let mut len = 0u64;
                let mut data = body.into_data_stream();
                while let Some(Ok(b)) = data.next().await {
                    hash.update(&b);
                    len += b.len() as u64;
                }
                Json(json!({ "len": len, "sha": format!("{:x}", hash.finalize()) }))
            }),
        )
        .route("/files/refuse", axum::routing::put(|| async { StatusCode::PAYLOAD_TOO_LARGE }))
        .route(
            "/files/gen/{n}",
            get(|axum::extract::Path(n): axum::extract::Path<u64>| async move {
                let pieces = (0..n.div_ceil(100_000)).map(move |i| {
                    let from = i * 100_000;
                    let to = (from + 100_000).min(n);
                    Ok::<_, std::io::Error>(axum::body::Bytes::from((from..to).map(|x| (x % 251) as u8).collect::<Vec<u8>>()))
                });
                ([(header::CONTENT_LENGTH, n.to_string())], axum::body::Body::from_stream(futures_util::stream::iter(pieces)))
            }),
        )
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| async move {
            let ok = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {token}"));
            if ok {
                next.run(req).await
            } else {
                StatusCode::UNAUTHORIZED.into_response()
            }
        }))
}

struct World {
    hq: String,
    seen: Arc<Seen>,
    _hq_hub: Arc<Hub>,
    hq_db: sea_orm::DatabaseConnection,
    branch_hub: Arc<Hub>,
    branch_gw: Arc<Gateway>,
}

async fn world(connect_branch: bool) -> World {
    world_with(connect_branch, None).await
}

async fn world_with(connect_branch: bool, hq_throttle: Option<u64>) -> World {
    world_with_selector(connect_branch, hq_throttle, Selector::Cookie).await
}

async fn world_with_selector(connect_branch: bool, hq_throttle: Option<u64>, selector: Selector) -> World {
    world_with_selector_for(connect_branch, hq_throttle, |_| selector).await
}

async fn world_with_selector_for(connect_branch: bool, hq_throttle: Option<u64>, selector: impl FnOnce(String) -> Selector) -> World {
    world_for(connect_branch, hq_throttle, false, false, selector).await
}

async fn world_for(connect_branch: bool, hq_throttle: Option<u64>, browser_handoff: bool, local_sign_in: bool, selector: impl FnOnce(String) -> Selector) -> World {
    let seen = Arc::new(Seen::default());
    let codeg_url = fake_codeg(seen.clone()).await;

    // Headquarters.
    let hq_db = onehall_store::testing::fresh_in_memory_db().await.conn;
    store::set_identity(&hq_db, "hq", "hq").await.unwrap();
    let mut hq_hub = Hub::with_retry(hq_db.clone(), Duration::from_millis(40));
    if let Some(bps) = hq_throttle {
        hq_hub = hq_hub.throttled(bps);
    }
    // The headquarters has a Codeg of its own beside it, too.
    let hq_gw = Gateway::new(
        hq_hub.clone(),
        HQ_TOKEN.into(),
        Some(Codeg { base: url::Url::parse(&codeg_url).unwrap(), token: CODEG_TOKEN.into() }),
    );
    hq_gw.set_local(own_router("hq", HQ_TOKEN));
    hq_hub.attach_gateway(hq_gw.clone());
    let (id, secret) = store::register_peer(&hq_db, "br").await.unwrap();
    let state = Arc::new(WebState {
        sessions: Sessions::default(),
        token: HQ_TOKEN.into(),
        gateway: hq_gw,
        hub: hq_hub.clone(),
        db: hq_db.clone(),
        selector: selector(id.clone()),
        browser_handoff,
        local_sign_in,
        web_dir: std::env::var_os("ONEHALL_BROWSER_WEB_DIR").map(std::path::PathBuf::from),
    });
    let app = Router::new()
        .route("/relay/ws", get(relay_ws))
        .layer(Extension(hq_hub.clone()))
        .merge(web::routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(state, web::codeg_gate));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hq = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap()
    });

    // A branch, dialled in.
    let bdb = onehall_store::testing::fresh_in_memory_db().await.conn;
    store::set_identity(&bdb, "br", "branch").await.unwrap();
    store::save_link(&bdb, &format!("ws://{hq}/relay/ws"), &id, &secret).await.unwrap();
    let branch_hub = Hub::with_retry(bdb, Duration::from_millis(40));
    let bgw = Gateway::new(
        branch_hub.clone(),
        BRANCH_TOKEN.into(),
        Some(Codeg { base: url::Url::parse(&codeg_url).unwrap(), token: CODEG_TOKEN.into() }),
    );
    bgw.set_local(own_router("br", BRANCH_TOKEN));
    branch_hub.attach_gateway(bgw.clone());
    let branch_gw = bgw;
    if connect_branch {
        branch_hub.spawn_client();
        for _ in 0..200 {
            if hq_hub.connected().contains(&"br".to_owned()) && branch_hub.uplink_up() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    World { hq, seen, _hq_hub: hq_hub, hq_db, branch_hub, branch_gw }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

// If a shared selector cookie can override the hostname, tabs for different
// machines silently send work to the last machine opened in another tab.
#[tokio::test]
async fn codeg_identity_and_requests_follow_each_tabs_host_not_another_tabs_cookie() {
    let w = world_with_selector(true, None, Selector::Subdomain { base: "hall.example.com".into() }).await;
    let session = login(&w).await;
    let cookie = format!("{session}; onehall_branch=%40local");
    let response = client().get(format!("http://{}/", w.hq))
        .header("host", "br.hall.example.com").header("cookie", &cookie).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body = response.text().await.unwrap();
    assert!(body.contains("id=\"onehall-identity-data\""), "missing the machine identity on the Codeg document");
    assert!(body.contains("/_hall/gateway/identity.js"));
    assert!(body.contains("<h1>codeg home</h1>"));
    assert!(!body.contains(HQ_TOKEN) && !body.contains(BRANCH_TOKEN) && !body.contains(CODEG_TOKEN));

    let identity: Value = client().get(format!("http://{}/_hall/gateway/identity", w.hq))
        .header("host", "br.hall.example.com").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    let peer = store::list_peers(&w.hq_db).await.unwrap().into_iter().find(|p| p.name == "br").unwrap();
    assert_eq!(identity["hallId"], peer.hall_id);
    assert_eq!(identity["name"], "br");
    assert_eq!(identity["online"], true);
    assert_eq!(identity["isolated"], true);

    // Another tab changes the shared cookie; the first tab still reaches br.
    let identity2: Value = client().get(format!("http://{}/_hall/gateway/identity", w.hq))
        .header("host", "br.hall.example.com").header("cookie", format!("{session}; onehall_branch=elsewhere"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(identity2["hallId"], identity["hallId"]);
    let echo: Value = client().post(format!("http://{}/api/echo", w.hq))
        .header("host", "br.hall.example.com").header("cookie", &cookie).body("branch-only")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(echo, json!({ "echo": "branch-only", "authorized": true }));

    let js = client().get(format!("http://{}/_hall/gateway/identity.js", w.hq))
        .header("cookie", &session).send().await.unwrap();
    assert_eq!(js.status(), 200);
    assert!(js.headers().get("content-type").unwrap().to_str().unwrap().contains("javascript"));
    assert_eq!(client().get(format!("http://{}/_hall/gateway/identity", w.hq))
        .header("host", "br.hall.example.com").send().await.unwrap().status(), 401);
}

#[tokio::test]
async fn local_codeg_identity_uses_the_local_registered_id_and_name() {
    let w = world(false).await;
    let session = login(&w).await;
    let response = client().get(format!("http://{}/_hall/gateway/identity", w.hq))
        .header("cookie", format!("{session}; onehall_branch=%40local")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let identity: Value = response.json().await.unwrap();
    assert_eq!(identity["hallId"], store::identity(&w.hq_db).await.unwrap().unwrap().hall_id);
    assert_eq!(identity["name"], "hq");
    assert_eq!(identity["isolated"], false);
}

#[tokio::test]
async fn explicit_hosts_bind_registered_ids_and_never_fall_back_to_a_shared_cookie() {
    let w = world_with_selector_for(true, None, |id| Selector::Hosts { halls: [
        ("hq.hall.example.com".into(), "@local".into()), ("intel.hall.example.com".into(), id),
    ].into() }).await;
    let session = login(&w).await;
    let cookie = format!("{session}; onehall_branch=%40local");
    let request = |path: &str, host: &str| client().get(format!("http://{}{path}", w.hq)).header("host", host).header("cookie", &cookie);
    let first: Value = request("/_hall/gateway/identity", "intel.hall.example.com").send().await.unwrap().json().await.unwrap();
    assert_eq!(first["name"], "br");
    assert_eq!(first["isolated"], true);
    let id = first["hallId"].as_str().unwrap();
    store::rename_peer(&w.hq_db, id, "IntelMac renamed").await.unwrap();
    let renamed: Value = request("/_hall/gateway/identity", "intel.hall.example.com").send().await.unwrap().json().await.unwrap();
    assert_eq!(renamed["hallId"], id);
    assert_eq!(renamed["name"], "IntelMac renamed");
    // Requests still reach that ID on the existing link even while its old
    // connection name and the newly registered display name differ.
    let page = request("/workspace", "intel.hall.example.com").send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("Codeg gateway test"));
    w._hq_hub.kick("br");
    for _ in 0..100 {
        if w._hq_hub.connected().contains(&"IntelMac renamed".into()) { break; }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let page = request("/workspace", "intel.hall.example.com").send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("Codeg gateway test"));
    let local: Value = request("/_hall/gateway/identity", "hq.hall.example.com").send().await.unwrap().json().await.unwrap();
    assert_eq!(local["name"], "hq");
    assert_ne!(local["hallId"], first["hallId"]);
    let legacy: Value = request("/_hall/gateway/identity", "127.0.0.1:7420").send().await.unwrap().json().await.unwrap();
    assert_eq!(legacy["hallId"], local["hallId"]);
    assert_eq!(legacy["isolated"], false);
    let open: Value = client().post(format!("http://{}/_hall/gateway/open", w.hq))
        .header("host", "hq.hall.example.com").header("x-forwarded-proto", "https").header("cookie", &cookie)
        .json(&json!({ "branch": "IntelMac renamed" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(open["url"], "https://intel.hall.example.com/workspace");
}

#[tokio::test]
async fn browser_handoff_signs_in_the_selected_host_once() {
    let world = world_for(true, None, true, false, |id| Selector::Hosts { halls: [
        ("hall.example.com".into(), "@local".into()),
        ("intel.hall.example.com".into(), id),
        ("windows.hall.example.com".into(), "other-peer".into()),
    ].into() }).await;
    let hq = "hall.example.com";
    let intel = "intel.hall.example.com";
    let windows = "windows.hall.example.com";
    let endpoint = "/_hall/auth/handoff";
    let browser = client();
    let post = |path: &str, host: &str| browser.post(format!("http://{}{path}", world.hq))
        .header("host", host).header("x-forwarded-proto", "https").header("origin", format!("https://{host}"));
    let session = login(&world).await;
    let open = || async {
        post("/_hall/gateway/open", hq).header("cookie", &session).json(&json!({ "branch": "br" }))
            .send().await.unwrap().json::<Value>().await.unwrap()
    };
    let base = format!("https://{intel}{endpoint}#");
    let opened = open().await;
    let ticket = opened["url"].as_str().unwrap().strip_prefix(&base).expect("short-lived ticket in URL fragment");
    assert!(!ticket.contains(&session));
    let payload = json!({ "ticket": ticket });
    let denied = post(endpoint, windows).json(&payload).send().await.unwrap();
    assert_eq!(denied.status(), 403);
    assert!(denied.headers().get("set-cookie").is_none());
    let page = browser.get(format!("http://{}{endpoint}", world.hq))
        .header("host", intel).header("x-forwarded-proto", "https").send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers()["cache-control"], "no-store");
    assert_eq!(page.headers()["referrer-policy"], "no-referrer");
    assert!(page.headers().contains_key("content-security-policy"));
    assert_eq!(browser.post(format!("http://{}{endpoint}", world.hq)).header("host", intel)
        .header("x-forwarded-proto", "https").header("origin", "https://other.test")
        .json(&payload).send().await.unwrap().status(), 403);
    let accepted = post(endpoint, intel).json(&payload).send().await.unwrap();
    assert_eq!(accepted.status(), 204);
    assert_eq!(accepted.headers()["x-onehall-handoff"], "1");
    let c = accepted.headers()["set-cookie"].to_str().unwrap();
    assert!(c.starts_with("onehall_session=") && c.contains("HttpOnly") && c.contains("Secure") && !c.contains("Domain="));
    let work = browser.get(format!("http://{}/workspace", world.hq)).header("host", intel)
        .header("cookie", c.split(';').next().unwrap()).send().await.unwrap();
    assert_eq!(work.status(), 200);
    assert!(work.text().await.unwrap().contains("Codeg gateway test"));
    assert_eq!(post(endpoint, intel).json(&payload).send().await.unwrap().status(), 403);

    let opened = open().await;
    let ticket = opened["url"].as_str().unwrap().strip_prefix(&base).unwrap();
    let logged_out = post("/_hall/auth/logout", hq).header("cookie", &session).send().await.unwrap();
    assert_eq!(logged_out.status(), 200);
    assert_eq!(post(endpoint, intel).json(&json!({ "ticket": ticket })).send().await.unwrap().status(), 403);
}

#[tokio::test]
async fn opted_in_local_browser_can_start_a_session_from_loopback_only() {
    let world = world_for(false, None, false, true, |_| Selector::Cookie).await;
    let browser = client();
    let me = format!("http://{}/_hall/auth/me", world.hq);
    let local = || browser.get(&me).header("sec-fetch-site", "same-origin");
    assert_eq!(browser.get(&me).send().await.unwrap().status(), 401);
    assert_eq!(local().header("host", "public.example").send().await.unwrap().status(), 401);
    assert_eq!(local().header("x-forwarded-for", "203.0.113.7").send().await.unwrap().status(), 401);
    assert_eq!(local().header("forwarded", "for=203.0.113.7").send().await.unwrap().status(), 401);
    assert_eq!(browser.get(&me).header("sec-fetch-site", "cross-site").send().await.unwrap().status(), 401);
    assert_eq!(browser.get(format!("http://{}/_hall/gateway/branches", world.hq))
        .header("sec-fetch-site", "same-origin").send().await.unwrap().status(), 401);
    let accepted = local().send().await.unwrap();
    assert_eq!(accepted.status(), 200);
    let cookie = accepted.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    assert!(cookie.starts_with("onehall_session="));
    assert_eq!(browser.get(&me).header("cookie", cookie).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn cached_codeg_navigation_is_refetched_and_first_login_keeps_the_deep_link() {
    let w = world_with_selector(false, None, Selector::Hosts { halls: [("hq.hall.example.com".into(), "@local".into())].into() }).await;
    let url = format!("http://{}/workspace?session=abc", w.hq);
    let out = client().get(&url).header("host", "hq.hall.example.com").send().await.unwrap();
    assert_eq!(out.status(), 307);
    assert_eq!(out.headers().get("location").unwrap(), "/_hall/?returnTo=%2Fworkspace%3Fsession%3Dabc");
    let session = login(&w).await;
    let response = client().get(format!("http://{}/", w.hq)).header("host", "hq.hall.example.com")
        .header("cookie", session).header("accept", "text/html").header("if-none-match", "old-codeg-page")
        .header("if-modified-since", "Mon, 01 Jan 2024 00:00:00 GMT").send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("onehall-identity-data"));
}

#[test]
fn browser_host_configuration_rejects_urls_invalid_names_and_missing_headquarters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    for bad in [json!({}), json!({ "hq.example": "@local", "https://bad.example": "id" }),
        json!({ "hq.example": "@local", "good.example": "" }), json!({ "branch.example": "id" }),
        json!({ "hq.example": "@local", "other.example": "@local" })] {
        std::fs::write(&path, bad.to_string()).unwrap();
        assert!(web::browser_hosts(&path).is_err());
    }
    std::fs::write(&path, json!({ "hq.example": "@local", "intel.example": "stable-id" }).to_string()).unwrap();
    assert!(web::browser_hosts(&path).is_ok());
}

/// Manual browser check: private test databases, loopback ports, fake Codeg,
/// no model calls. Write STOP into the fixture directory to close all sockets.
#[tokio::test]
#[ignore = "manual browser fixture; ONEHALL_BROWSER_FIXTURE must name a fresh private directory"]
async fn browser_identity_fixture() {
    let dir = std::path::PathBuf::from(std::env::var("ONEHALL_BROWSER_FIXTURE").expect("fixture directory"));
    assert!(!dir.exists());
    std::fs::create_dir_all(&dir).unwrap();
    let mut worlds = Vec::new();
    let mut entries = Vec::new();
    let mut numbers = serde_json::Map::new();
    for (number, name) in [("00", "威武霸气堂"), ("01", "IntelMac"), ("02", "Windows"), ("03", "MacBookPro")] {
        let host = format!("hall{number}.localhost");
        let w = world_with_selector(false, None, Selector::Hosts { halls: [(host.clone(), "@local".into())].into() }).await;
        store::set_identity(&w.hq_db, name, "hq").await.unwrap();
        let me = store::identity(&w.hq_db).await.unwrap().unwrap();
        numbers.insert(me.hall_id, json!(number));
        entries.push(json!({ "url": format!("http://{}", w.hq.replace("127.0.0.1", &host)), "name": name, "number": number }));
        worlds.push(w);
    }
    std::env::set_var("ONEHALL_DISPLAY_NUMBERS", Value::Object(numbers).to_string());
    std::fs::write(dir.join("halls.json"), serde_json::to_vec(&entries).unwrap()).unwrap();
    for _ in 0..600 {
        if dir.join("STOP").exists() { break; }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    drop(worlds);
}

/// Logs in; returns the `Cookie` header value.
async fn login(w: &World) -> String {
    let res = client().post(format!("http://{}/_hall/auth/login", w.hq)).json(&json!({ "password": HQ_TOKEN })).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let set = res.headers().get("set-cookie").unwrap().to_str().unwrap().to_owned();
    set.split(';').next().unwrap().to_owned()
}

// -------------------------------------------------------------------- tests

#[tokio::test]
async fn login_sets_an_http_only_lax_cookie_and_the_api_needs_it() {
    let w = world(false).await;
    let url = |p: &str| format!("http://{}{p}", w.hq);
    assert_eq!(client().get(url("/_hall/auth/me")).send().await.unwrap().status(), 401);
    assert_eq!(client().post(url("/_hall/api/ping")).body("x").send().await.unwrap().status(), 401);
    let bad = client().post(url("/_hall/auth/login")).json(&json!({ "password": "nope" })).send().await.unwrap();
    assert_eq!(bad.status(), 401);
    assert!(bad.headers().get("set-cookie").is_none());

    let res = client().post(url("/_hall/auth/login")).json(&json!({ "password": HQ_TOKEN })).send().await.unwrap();
    let set = res.headers().get("set-cookie").unwrap().to_str().unwrap().to_owned();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"), "{set}");
    assert!(!set.contains(HQ_TOKEN), "the password is not the cookie");
    let cookie = set.split(';').next().unwrap().to_owned();

    let me: Value = client().get(url("/_hall/auth/me")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["hall"]["name"], "hq");
    // The owner token is added in the server; the browser sends only the cookie.
    let ping: Value = client().post(url("/_hall/api/ping")).header("cookie", &cookie).body("hello").send().await.unwrap().json().await.unwrap();
    assert_eq!(ping, json!({ "hall": "hq", "got": "hello" }));
    let cross: Value = client().post(url("/_hall/cross/ping")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(cross["hall"], "hq");

    // Logout ends the session for good.
    client().post(url("/_hall/auth/logout")).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(client().get(url("/_hall/auth/me")).header("cookie", &cookie).send().await.unwrap().status(), 401);
}

#[tokio::test]
async fn too_many_wrong_passwords_are_slowed() {
    let w = world(false).await;
    for _ in 0..5 {
        let r = client().post(format!("http://{}/_hall/auth/login", w.hq)).json(&json!({ "password": "no" })).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }
    let r = client().post(format!("http://{}/_hall/auth/login", w.hq)).json(&json!({ "password": HQ_TOKEN })).send().await.unwrap();
    assert_eq!(r.status(), 429);
}

#[tokio::test]
async fn a_page_of_another_site_cannot_act_with_the_cookie() {
    let w = world(false).await;
    let cookie = login(&w).await;
    let r = client()
        .post(format!("http://{}/_hall/api/ping", w.hq))
        .header("cookie", &cookie)
        .header("origin", "http://evil.example")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let own = client()
        .post(format!("http://{}/_hall/api/ping", w.hq))
        .header("cookie", &cookie)
        .header("origin", format!("http://{}", w.hq))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 200);
    let login_cross = client()
        .post(format!("http://{}/_hall/auth/login", w.hq))
        .header("origin", "http://evil.example")
        .json(&json!({ "password": HQ_TOKEN }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_cross.status(), 403);
}

#[tokio::test]
async fn the_branch_list_shows_who_is_connected() {
    let w = world(false).await;
    let cookie = login(&w).await;
    let list = || async {
        client().get(format!("http://{}/_hall/gateway/branches", w.hq)).header("cookie", &cookie).send().await.unwrap().json::<Value>().await.unwrap()
    };
    let before = list().await;
    assert_eq!(before["self"]["name"], "hq");
    assert_eq!(before["branches"][0]["name"], "br");
    assert_eq!(before["branches"][0]["online"], false);
    w.branch_hub.spawn_client();
    for _ in 0..100 {
        if list().await["branches"][0]["online"] == true {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("the branch never showed as online");
}

#[tokio::test]
async fn a_branch_is_reached_through_its_own_link_with_its_own_token() {
    let w = world(true).await;
    let cookie = login(&w).await;
    let url = |p: &str| format!("http://{}{p}", w.hq);
    let r: Value = client().post(url("/_hall/b/br/api/ping")).header("cookie", &cookie).body("to-branch").send().await.unwrap().json().await.unwrap();
    assert_eq!(r, json!({ "hall": "br", "got": "to-branch" }), "answered by the branch, authorised there");
    let c: Value = client().post(url("/_hall/b/br/cross/ping")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(c["hall"], "br");
    // No session, no branch.
    assert_eq!(client().post(url("/_hall/b/br/api/ping")).send().await.unwrap().status(), 401);
    // A name nobody registered.
    assert_eq!(client().post(url("/_hall/b/nobody/api/ping")).header("cookie", &cookie).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn machine_map_reads_only_the_primary_name_through_the_selected_hall() {
    let w = world(true).await;
    let cookie = login(&w).await;
    let url = format!("http://{}/_hall/gateway/primary_assistant", w.hq);
    for branch in [None, Some("br")] {
        let response = client().post(&url).header("cookie", &cookie)
            .json(&json!({ "branch": branch })).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.json::<Value>().await.unwrap(), json!({"name":"主助手"}));
    }
    assert_eq!(client().post(&url).json(&json!({})).send().await.unwrap().status(), 401);
    assert_eq!(client().post(&url).header("cookie", cookie).json(&json!({"branch":"missing"})).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn a_branch_that_is_away_answers_bad_gateway() {
    let w = world(false).await;
    let cookie = login(&w).await;
    let r = client().post(format!("http://{}/_hall/b/br/api/ping", w.hq)).header("cookie", &cookie).body("x").send().await.unwrap();
    assert_eq!(r.status(), 502);
}

#[tokio::test]
async fn only_api_and_cross_are_offered_on_a_branch() {
    let w = world(true).await;
    let cookie = login(&w).await;
    // There is no route for anything else under /_hall/b/…
    let r = client().post(format!("http://{}/_hall/b/br/relay/ws", w.hq)).header("cookie", &cookie).send().await.unwrap();
    assert!(matches!(r.status().as_u16(), 404 | 405), "{}", r.status());
    // And the branch itself refuses a path outside its API (even if asked through the link).
    let gw = &w.branch_gw;
    let refused = gw.serve_local("POST", "/mcp-api/dispatch", &vec![], vec![]).await;
    assert_eq!(refused.status, 403);
    let refused = gw.serve_local("GET", "/api/ping", &vec![], vec![]).await;
    assert_eq!(refused.status, 403);
    let refused = gw.serve_local("POST", "/api/../relay/ws", &vec![], vec![]).await;
    assert_eq!(refused.status, 403);
    assert_eq!(gw.serve_local("POST", "/api/ping", &vec![], b"ok".to_vec()).await.status, 200);
}

#[tokio::test]
async fn entering_a_branchs_codeg_proxies_the_same_paths_and_keeps_the_token_on_the_branch() {
    let w = world(true).await;
    let session = login(&w).await;
    let url = |p: &str| format!("http://{}{p}", w.hq);

    let open = client().post(url("/_hall/gateway/open")).header("cookie", &session).json(&json!({ "branch": "br" })).send().await.unwrap();
    assert_eq!(open.status(), 200);
    let branch_cookie = open.headers().get("set-cookie").unwrap().to_str().unwrap().to_owned();
    assert!(branch_cookie.contains("HttpOnly") && branch_cookie.contains("SameSite=Lax"));
    let both = format!("{session}; {}", branch_cookie.split(';').next().unwrap());

    // The page, at its own path, with the branch's token added over there.
    let page = client().get(url("/")).header("cookie", &both).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let headers = format!("{:?}", page.headers());
    assert!(!headers.contains(CODEG_TOKEN), "no token in headers: {headers}");
    assert!(page.headers().get("set-cookie").is_none(), "upstream cookies must not reach the browser");
    let body = page.text().await.unwrap();
    assert!(body.contains("<h1>codeg home</h1>"));

    // Codeg's `/api` is Codeg's, not the headquarters', while inside.
    let echo = client().post(url("/api/echo")).header("cookie", &both).body("payload").send().await.unwrap();
    assert_eq!(echo.status(), 200);
    let text = echo.text().await.unwrap();
    assert!(text.contains("payload") && text.contains("\"authorized\":true"), "{text}");
    assert!(!text.contains(CODEG_TOKEN));

    // Redirects stay on this origin.
    let redir = client().get(url("/redir")).header("cookie", &both).send().await.unwrap();
    assert_eq!(redir.status(), 302);
    assert_eq!(redir.headers().get("location").unwrap(), "/landing");

    // The session and branch cookies never went upstream.
    assert!(w.seen.cookies.lock().unwrap().iter().all(|c| c.is_empty()), "{:?}", w.seen.cookies.lock().unwrap());

    // Without the session the branch cookie alone gets nothing from Codeg.
    let only_branch = branch_cookie.split(';').next().unwrap().to_owned();
    let denied = client().get(url("/")).header("cookie", &only_branch).send().await.unwrap();
    assert_ne!(denied.text().await.unwrap(), "<h1>codeg home</h1>");
    // OneHall's own pages keep working inside.
    let own = client().get(url("/_hall/auth/me")).header("cookie", &both).send().await.unwrap();
    assert_eq!(own.status(), 200);

    // Leaving clears the choice: `/` goes back to OneHall.
    let leave = client().post(url("/_hall/gateway/leave")).header("cookie", &both).send().await.unwrap();
    let cleared = leave.headers().get("set-cookie").unwrap().to_str().unwrap().to_owned();
    assert!(cleared.contains("Max-Age=0"));
    let home = client().get(url("/")).header("cookie", &session).send().await.unwrap();
    assert_eq!(home.status(), 307);
    assert_eq!(home.headers().get("location").unwrap(), "/_hall/");
}

#[tokio::test]
async fn a_branch_without_codeg_is_not_entered() {
    let w = world(true).await;
    // A second branch with no Codeg configured.
    let (id, secret) = store::register_peer(&w.hq_db, "plain").await.unwrap();
    let pdb = onehall_store::testing::fresh_in_memory_db().await.conn;
    store::set_identity(&pdb, "plain", "branch").await.unwrap();
    store::save_link(&pdb, &format!("ws://{}/relay/ws", w.hq), &id, &secret).await.unwrap();
    let hub = Hub::with_retry(pdb, Duration::from_millis(40));
    let gw = Gateway::new(hub.clone(), "t".into(), None);
    gw.set_local(own_router("plain", "t"));
    hub.attach_gateway(gw);
    hub.spawn_client();
    for _ in 0..100 {
        if w._hq_hub.connected().contains(&"plain".to_owned()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let session = login(&w).await;
    let r = client().post(format!("http://{}/_hall/gateway/open", w.hq)).header("cookie", &session).json(&json!({ "branch": "plain" })).send().await.unwrap();
    assert_eq!(r.status(), 502);
    assert!(r.headers().get("set-cookie").is_none());
}

#[tokio::test]
async fn the_codeg_websocket_goes_through_with_the_token_added_on_the_branch() {
    let w = world(true).await;
    let session = login(&w).await;
    let open = client().post(format!("http://{}/_hall/gateway/open", w.hq)).header("cookie", &session).json(&json!({ "branch": "br" })).send().await.unwrap();
    let both = format!("{session}; {}", open.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap());

    let mut req = format!("ws://{}/ws", w.hq).into_client_request().unwrap();
    // The browser offers its protocol and, wrongly, a token of its own.
    req.headers_mut().insert("sec-websocket-protocol", "codeg-events, codeg-token.YnJvd3Nlci1zdHVmZg".parse().unwrap());
    req.headers_mut().insert("cookie", both.parse().unwrap());
    let (mut ws, res) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(res.headers().get("sec-websocket-protocol").unwrap(), "codeg-events");
    ws.send(M::Text("hi".into())).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(got.into_text().unwrap().as_str(), "echo:hi");
    ws.send(M::Binary(vec![1, 2, 3].into())).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(got.into_data().as_ref(), &[1, 2, 3]);
    // What Codeg saw: the browser's own token is gone, the branch's is there.
    let offered = w.seen.ws_protocols.lock().unwrap().last().cloned().unwrap();
    assert!(!offered.contains("YnJvd3Nlci1zdHVmZg"), "{offered}");
    assert!(offered.contains("codeg-events"));
    assert!(offered.contains(&format!("codeg-token.{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CODEG_TOKEN))));
    // Closing from the browser ends the upstream side too (no panic, no hang).
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn the_websocket_needs_a_session_and_the_same_origin() {
    let w = world(true).await;
    let session = login(&w).await;
    let open = client().post(format!("http://{}/_hall/gateway/open", w.hq)).header("cookie", &session).json(&json!({ "branch": "br" })).send().await.unwrap();
    let branch_cookie = open.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_owned();
    let try_ws = |cookie: String, origin: Option<&str>| {
        let url = format!("ws://{}/ws", w.hq);
        let origin = origin.map(str::to_owned);
        async move {
            let mut req = url.into_client_request().unwrap();
            req.headers_mut().insert("sec-websocket-protocol", "codeg-events".parse().unwrap());
            req.headers_mut().insert("cookie", cookie.parse().unwrap());
            if let Some(o) = origin {
                req.headers_mut().insert("origin", o.parse().unwrap());
            }
            tokio_tungstenite::connect_async(req).await.map(|_| ()).map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(r) => r.status().as_u16(),
                _ => 0,
            })
        }
    };
    // Only the branch cookie: not signed in, nothing proxied (the headquarters has no /ws).
    assert!(try_ws(branch_cookie.clone(), None).await.is_err());
    // A page of another site.
    let both = format!("{session}; {branch_cookie}");
    assert_eq!(try_ws(both.clone(), Some("http://evil.example")).await, Err(403));
    // Its own page.
    assert!(try_ws(both, Some(&format!("http://{}", w.hq))).await.is_ok());
}

#[test]
fn a_subdomain_selects_the_branch_when_that_mode_is_on() {
    let sel = Selector::Subdomain { base: "hall.example.com".into() };
    let host = |h: &str| {
        let mut m = HeaderMap::new();
        m.insert(header::HOST, h.parse().unwrap());
        m
    };
    assert_eq!(sel.branch(&host("br.hall.example.com")).as_deref(), Some("br"));
    assert_eq!(sel.branch(&host("BR.Hall.Example.com:8443")).as_deref(), Some("br"));
    assert_eq!(sel.branch(&host("hall.example.com")), None);
    assert_eq!(sel.branch(&host("a.b.hall.example.com")), None);
    assert_eq!(sel.branch(&host("evil.com")), None);
    // The cookie selector ignores the host and reads its cookie.
    let mut m = host("br.hall.example.com");
    assert_eq!(Selector::Cookie.branch(&m), None);
    m.insert(header::COOKIE, "onehall_branch=my%20branch".parse().unwrap());
    assert_eq!(Selector::Cookie.branch(&m).as_deref(), Some("my branch"));
}

#[tokio::test]
async fn the_headquarters_own_codeg_is_entered_the_same_way_without_the_relay() {
    // No branch is connected: nothing here may go through the relay.
    let w = world(false).await;
    let session = login(&w).await;
    let url = |p: &str| format!("http://{}{p}", w.hq);
    let list: Value = client().get(url("/_hall/gateway/branches")).header("cookie", &session).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["localCodeg"], true);

    let open = client().post(url("/_hall/gateway/open")).header("cookie", &session).json(&json!({ "branch": "@local" })).send().await.unwrap();
    assert_eq!(open.status(), 200);
    let both = format!("{session}; {}", open.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap());

    let page = client().get(url("/")).header("cookie", &both).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(!format!("{:?}", page.headers()).contains(CODEG_TOKEN));
    assert!(page.text().await.unwrap().contains("<h1>codeg home</h1>"));
    let echo = client().post(url("/api/echo")).header("cookie", &both).body("payload").send().await.unwrap().text().await.unwrap();
    assert!(echo.contains("payload") && echo.contains("\"authorized\":true"), "{echo}");
    assert!(w.seen.cookies.lock().unwrap().iter().all(|c| c.is_empty()));

    let mut req = format!("ws://{}/ws", w.hq).into_client_request().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", "codeg-events, codeg-token.YnJvd3Nlci1zdHVmZg".parse().unwrap());
    req.headers_mut().insert("cookie", both.parse().unwrap());
    let (mut ws, res) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(res.headers().get("sec-websocket-protocol").unwrap(), "codeg-events");
    ws.send(M::Text("hi".into())).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(got.into_text().unwrap().as_str(), "echo:hi");
    let offered = w.seen.ws_protocols.lock().unwrap().last().cloned().unwrap();
    assert!(!offered.contains("YnJvd3Nlci1zdHVmZg"), "{offered}");
    assert!(offered.contains(&format!("codeg-token.{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CODEG_TOKEN))));
    ws.close(None).await.unwrap();

    // Without a login it is not reachable.
    let anon = client().get(url("/")).header("cookie", both.split("; ").nth(1).unwrap()).send().await.unwrap();
    assert_ne!(anon.text().await.unwrap(), "<h1>codeg home</h1>");
}

fn pattern_sha(n: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for from in (0..n).step_by(100_000) {
        let to = (from + 100_000).min(n);
        h.update((from..to).map(|x| (x % 251) as u8).collect::<Vec<u8>>());
    }
    format!("{:x}", h.finalize())
}

#[tokio::test]
async fn a_body_far_over_the_buffered_limit_goes_up_and_down_through_the_relay() {
    let w = world(true).await;
    let cookie = login(&w).await;
    // 48 MiB: more than a buffered request could carry (32 MiB).
    let n: u64 = 48 * 1024 * 1024;
    let pieces = (0..n.div_ceil(100_000)).map(move |i| {
        let from = i * 100_000;
        let to = (from + 100_000).min(n);
        Ok::<_, std::io::Error>(axum::body::Bytes::from((from..to).map(|x| (x % 251) as u8).collect::<Vec<u8>>()))
    });
    let up: Value = client()
        .put(format!("http://{}/_hall/b/br/files/sink", w.hq))
        .header("cookie", &cookie)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(pieces)))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(up["len"], n);
    assert_eq!(up["sha"], pattern_sha(n));
    // And down, hashed as it arrives.
    let res = client().get(format!("http://{}/_hall/b/br/files/gen/{n}", w.hq)).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-length"].to_str().unwrap(), n.to_string());
    use sha2::{Digest, Sha256};
    let (mut h, mut got) = (Sha256::new(), 0u64);
    let mut s = res.bytes_stream();
    while let Some(b) = s.next().await {
        let b = b.unwrap();
        h.update(&b);
        got += b.len() as u64;
    }
    assert_eq!((got, format!("{:x}", h.finalize())), (n, pattern_sha(n)));
}

#[tokio::test]
async fn the_hall_own_files_stream_without_the_relay_and_only_files_are_open() {
    let w = world(false).await;
    let cookie = login(&w).await;
    let r = client().get(format!("http://{}/_hall/files/gen/250000", w.hq)).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.bytes().await.unwrap().len(), 250_000);
    // Without a session nothing is served; elsewhere on the hall nothing is reachable this way.
    assert_eq!(client().get(format!("http://{}/_hall/files/gen/10", w.hq)).send().await.unwrap().status(), 401);
    let r = client().get(format!("http://{}/_hall/files/%2e%2e/api/ping", w.hq)).header("cookie", &cookie).send().await.unwrap();
    assert!([403, 404, 405].contains(&r.status().as_u16()), "{}", r.status());
    // A branch that is away answers bad gateway, and a page of another site is refused.
    assert_eq!(client().get(format!("http://{}/_hall/b/br/files/gen/10", w.hq)).header("cookie", &cookie).send().await.unwrap().status(), 502);
    let r = client().put(format!("http://{}/_hall/files/sink", w.hq)).header("cookie", &cookie).header("origin", "http://evil.example").body("x").send().await.unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn a_branch_that_goes_mid_download_ends_the_answer_instead_of_hanging() {
    let w = world(true).await;
    let cookie = login(&w).await;
    let n: u64 = 200 * 1024 * 1024;
    let res = client().get(format!("http://{}/_hall/b/br/files/gen/{n}", w.hq)).header("cookie", &cookie).send().await.unwrap();
    let mut s = res.bytes_stream();
    let _ = s.next().await.unwrap().unwrap();
    // The branch's link is cut.
    w._hq_hub.kick("br");
    let end = tokio::time::timeout(Duration::from_secs(20), async {
        let mut total = 0u64;
        while let Some(b) = s.next().await {
            match b {
                Ok(b) => total += b.len() as u64,
                Err(_) => return (total, true),
            }
        }
        (total, false)
    })
    .await
    .expect("the answer ended");
    assert!(end.1 || end.0 < n, "it did not finish whole");
}

#[tokio::test]
async fn the_end_of_a_body_never_overtakes_its_last_pieces_on_a_slow_link() {
    // The headquarters writes 4 MiB/s, so data is always queued when the end comes.
    let w = world_with(true, Some(4 * 1024 * 1024)).await;
    let cookie = login(&w).await;
    for round in 0..3u64 {
        let n: u64 = 3 * 1024 * 1024 + 17 + round;
        let pieces = (0..n.div_ceil(100_000)).map(move |i| {
            let from = i * 100_000;
            let to = (from + 100_000).min(n);
            Ok::<_, std::io::Error>(axum::body::Bytes::from((from..to).map(|x| (x % 251) as u8).collect::<Vec<u8>>()))
        });
        let up: Value = client()
            .put(format!("http://{}/_hall/b/br/files/sink", w.hq))
            .header("cookie", &cookie)
            .body(reqwest::Body::wrap_stream(futures_util::stream::iter(pieces)))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!((up["len"].as_u64(), up["sha"].as_str().map(str::to_owned)), (Some(n), Some(pattern_sha(n))), "round {round}");
    }
}

#[tokio::test]
async fn an_early_answer_does_not_leave_the_rest_of_the_body_hanging() {
    let w = world(true).await;
    let cookie = login(&w).await;
    // The branch answers 413 at once, without reading; a second request on the
    // same connection must still go through promptly.
    let c = reqwest::Client::builder().pool_max_idle_per_host(1).build().unwrap();
    let big = vec![1u8; 20 * 1024 * 1024];
    let t = std::time::Instant::now();
    let r = c.put(format!("http://{}/_hall/b/br/files/refuse", w.hq)).header("cookie", &cookie).body(big).send().await;
    if let Ok(r) = r {
        assert_eq!(r.status(), 413);
    }
    let r = tokio::time::timeout(Duration::from_secs(10), c.get(format!("http://{}/_hall/b/br/files/gen/1000", w.hq)).header("cookie", &cookie).send())
        .await
        .expect("the next request was not held up")
        .unwrap();
    assert_eq!(r.bytes().await.unwrap().len(), 1000);
    assert!(t.elapsed() < Duration::from_secs(15));
}

#[tokio::test]
async fn a_stream_is_known_the_moment_its_request_frame_is_handled() {
    // The first piece of a body follows its request frame at once; if the
    // stream were only opened by a task spawned later, that piece was lost.
    let w = world(true).await;
    let rid = "r-early".to_string();
    w.branch_gw.on_hq_frame(onehall_core::cross::wire::Frame::StreamReq { rid: rid.clone(), method: "PUT".into(), path: "/files/sink".into(), headers: Default::default() }, Vec::new());
    assert!(w.branch_gw.knows_stream(&rid));
}
