use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, net::IpAddr, path::Path, time::Duration};
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Offline,
    Unverified,
    Disconnected,
    Connected,
    Headquarters,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub name: String,
    pub number: Option<String>,
    pub health: Health,
    pub local_url: Option<String>,
    pub hq_url: Option<String>,
}

impl Status {
    pub fn offline(number: Option<&str>) -> Self {
        Self {
            name: "一堂".to_owned(),
            number: number.map(str::to_owned),
            health: Health::Offline,
            local_url: None,
            hq_url: None,
        }
    }
}

#[derive(Deserialize)]
struct Config {
    name: String,
    role: String,
    host: String,
    port: u16,
    #[serde(default)]
    env: ServiceEnv,
}

#[derive(Default, Deserialize)]
struct ServiceEnv {
    #[serde(rename = "ONEHALL_TOKEN")]
    owner_token: Option<String>,
}

#[derive(Deserialize)]
struct HallInfo {
    name: String,
    number: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    hq_url: String,
    enabled: bool,
}

fn local_base(host: &str, port: u16) -> Option<Url> {
    let host = match host {
        "" | "0.0.0.0" | "localhost" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    if port == 0 || !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return None;
    }
    if host.contains(':') {
        Url::parse(&format!("http://[{host}]:{port}/")).ok()
    } else {
        Url::parse(&format!("http://{host}:{port}/")).ok()
    }
}

fn management_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.host().is_none() {
        return None;
    }
    let scheme = match url.scheme() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.set_path("/_hall/");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn hq_online(rows: &Value) -> bool {
    rows.as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["alias"] == "@hq" && row["role"] == "hq" && row["online"] == true
        })
    })
}

async fn json_response<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Option<T> {
    request.send().await.ok()?.error_for_status().ok()?.json().await.ok()
}

pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(9))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
}

pub async fn read(client: &reqwest::Client, root: &Path, number: Option<&str>) -> Status {
    let mut result = Status::offline(number);
    let Some(config) = fs::read(root.join("service.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Config>(&bytes).ok()) else {
        return result;
    };
    result.name = config.name;
    let Some(base) = local_base(&config.host, config.port) else {
        result.health = Health::Unverified;
        return result;
    };
    let route = |path: &str| base.join(path).expect("fixed local route");
    let local_url = route("/_hall/");
    result.local_url = Some(local_url.to_string());
    let version = json_response::<Value>(client.get(route("/_hall/version")).timeout(Duration::from_secs(2))).await;
    if !version.as_ref().and_then(|v| v["version"].as_str()).is_some_and(|v| !v.is_empty()) {
        return result;
    }
    let info = json_response::<HallInfo>(client.get(route("/_hall/auth/login_info")).timeout(Duration::from_secs(2))).await;
    if let Some(info) = info {
        result.name = info.name;
        result.number = result.number.or(info.number);
    }
    if config.role == "hq" {
        result.health = Health::Headquarters;
        result.hq_url = result.local_url.clone();
        return result;
    }
    result.health = Health::Unverified;
    let token = config.env.owner_token.filter(|s| !s.trim().is_empty())
        .or_else(|| fs::read_to_string(root.join("data/server-token")).ok());
    let Some(token) = token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return result;
    };
    let request = |path| client.post(route(path)).bearer_auth(token).json(&json!({}));
    let (rows, link) = tokio::join!(
        json_response::<Value>(request("/cross/halls")),
        json_response::<Link>(request("/cross/link")),
    );
    if let Some(rows) = rows.filter(Value::is_array) {
        result.health = if hq_online(&rows) { Health::Connected } else { Health::Disconnected };
    }
    result.hq_url = link.filter(|link| link.enabled)
        .and_then(|link| management_url(&link.hq_url)).map(|url| url.to_string());
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn relay_urls_become_management_urls_without_credentials() {
        assert_eq!(
            management_url("wss://hall.example.test:8443/relay/ws?token=private").unwrap().as_str(),
            "https://hall.example.test:8443/_hall/"
        );
        assert!(management_url("wss://user:password@hall.example.test/relay/ws").is_none());
        assert!(management_url("file:///etc/hosts").is_none());
    }

    #[test]
    fn only_an_online_headquarters_counts_as_connected() {
        let branches_online = json!([{"role":"branch","online":true}]);
        assert!(!hq_online(&branches_online));
        let hq_offline = json!([{"alias":"@hq","role":"hq","online":false}]);
        assert!(!hq_online(&hq_offline));
        let hq_online_reply = json!([{"alias":"@hq","role":"hq","online":true}]);
        assert!(hq_online(&hq_online_reply));
    }

    #[test]
    fn bearer_requests_only_target_a_loopback_address() {
        assert_eq!(local_base("0.0.0.0", 47700).unwrap().as_str(), "http://127.0.0.1:47700/");
        assert_eq!(local_base("::", 47700).unwrap().as_str(), "http://[::1]:47700/");
        assert!(local_base("remote.example.test", 47700).is_none());
        assert!(local_base("10.0.0.3", 47700).is_none());
    }
    #[tokio::test]
    async fn a_branch_reports_disconnect_and_reconnect_without_using_a_browser_session() {
        use axum::{extract::State, http::{HeaderMap, StatusCode}, response::IntoResponse,
            routing::{get, post}, Json, Router};
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

        let reachable = Arc::new(AtomicBool::new(false));
        let server = Router::new()
            .route("/_hall/version", get(|| async { Json(json!({"version":"0.2.4"})) }))
            .route("/_hall/auth/login_info", get(|| async { Json(json!({"name":"测试分堂","number":"01"})) }))
            .route("/cross/link", post(|headers: HeaderMap| async move {
                if headers.get("authorization").is_some_and(|x| x == "Bearer fixture-token") {
                    return Json(json!({"hqUrl":"wss://hall.example.test/relay/ws?private=1","enabled":true})).into_response();
                }
                StatusCode::UNAUTHORIZED.into_response()
            }))
            .route("/cross/halls", post(|State(state): State<Arc<AtomicBool>>, headers: HeaderMap| async move {
                if headers.get("authorization").is_some_and(|x| x == "Bearer fixture-token") {
                    return Json(json!([{"alias":"@hq","role":"hq","online":state.load(Ordering::Relaxed)}])).into_response();
                }
                StatusCode::UNAUTHORIZED.into_response()
            }))
            .with_state(reachable.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let http = tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });

        let folder = tempfile::tempdir().unwrap();
        let data = folder.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("server-token"), "fixture-token").unwrap();
        fs::write(folder.path().join("service.json"), json!({
            "name":"本地旧名称","role":"branch","host":"127.0.0.1","port":port
        }).to_string()).unwrap();
        let http_client = client().unwrap();
        let state = read(&http_client, folder.path(), None).await;
        assert_eq!(state.health, Health::Disconnected);
        assert_eq!(state.name, "测试分堂");
        assert_eq!(state.number.as_deref(), Some("01"));
        assert_eq!(state.hq_url.as_deref(), Some("https://hall.example.test/_hall/"));

        reachable.store(true, Ordering::Relaxed);
        assert_eq!(read(&http_client, folder.path(), None).await.health, Health::Connected);
        fs::write(data.join("server-token"), "wrong").unwrap();
        assert_eq!(read(&http_client, folder.path(), None).await.health, Health::Unverified);

        http.abort();
        let _ = http.await;
        assert_eq!(read(&http_client, folder.path(), None).await.health, Health::Offline);
    }

}
