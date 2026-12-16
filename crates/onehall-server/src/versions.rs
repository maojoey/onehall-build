//! Owner-only inventory and one in-flight, Codeg-managed ACP update per hall.
use crate::cross_api::Cross;
use onehall_core::{codeg::Codeg, cross::model::invalid, error::HallError};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, sync::{Arc, Mutex}, time::Duration};

const AGENTS: [&str; 3] = ["claude_code", "codex", "antigravity"];

pub(super) fn parts(s: &str) -> Option<[u32; 3]> {
    let mut fields = s.split('.');
    let mut result = [0; 3];
    for n in &mut result {
        let field = fields.next()?;
        if !field.bytes().all(|b| b.is_ascii_digit()) { return None; }
        *n = field.parse().ok()?;
    }
    fields.next().is_none().then_some(result)
}

fn version(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| parts(s).is_some())
}

fn cli_version(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    text.lines().next()?.split_whitespace().take(2)
        .map(|s| s.trim_start_matches('v')).find(|s| parts(s).is_some()).map(str::to_owned)
}

pub(super) fn executable(name: &str) -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let path = if cfg!(windows) {
        match name {
            "codex" => {
                // Some Windows service accounts cannot traverse the current junction.
                let current = home.join(".codex/packages/standalone/current");
                std::fs::read_link(&current).unwrap_or(current).join("bin/codex.exe")
            },
            "agy" => PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("agy/bin/agy.exe"),
            _ => home.join(".local/bin/claude.exe"),
        }
    } else {
        home.join(".local/bin").join(name)
    };
    if path.is_absolute() && path.is_file() { return Some(path); }
    if cfg!(windows) && name == "codex" {
        let direct = home.join(".codex/packages/standalone/current/bin/codex.exe");
        if direct.is_file() { return Some(direct); }
    }
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?).filter(|p| p.is_absolute())
        .map(|p| p.join(&file)).find(|p| p.is_file())
}

async fn cli(name: &str) -> Option<String> {
    let mut cmd = tokio::process::Command::new(executable(name)?);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.arg("--version").kill_on_drop(true).stdin(Stdio::null()).stderr(Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(12), cmd.output()).await.ok()?.ok()?;
    if !output.status.success() { return None; }
    cli_version(&output.stdout)
}

fn adapter(rows: &Value, agent: &str) -> (Option<String>, Option<String>) {
    let Some(row) = rows.as_array().and_then(|list| list.iter().find(|r| r["agent_type"] == agent))
        else { return (None, None) };
    (version(&row["installed_version"]).map(str::to_owned), version(&row["registry_version"]).map(str::to_owned))
}

async fn read(codeg: Option<&Codeg>, command: &str) -> Value {
    let Some(c) = codeg else { return Value::Null };
    c.call_with_timeout(command, json!({}), Duration::from_secs(25)).await.unwrap_or_default()
}

pub async fn inventory(codeg: Option<&Codeg>) -> Value {
    let (health, rows, claude, codex, agy) = tokio::join!(
        read(codeg, "health"), read(codeg, "acp_list_agents"), cli("claude"), cli("codex"), cli("agy")
    );
    let agents: Vec<_> = AGENTS.into_iter().zip([claude, codex, agy]).map(|(id, cli)| {
        let (acp, target) = adapter(&rows, id);
        json!({"id":id,"cli":cli,"acp":acp,"target":target})
    }).collect();
    json!({"codeg":version(&health["version"]), "agents":agents})
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    agent: String,
    current: String,
    target: String,
}

impl Request {
    pub(super) fn parse(body: Value) -> Result<Self, HallError> {
        let req: Self = serde_json::from_value(body).map_err(|_| invalid("升级参数不完整"))?;
        if !AGENTS.contains(&req.agent.as_str()) || !matches!((parts(&req.current), parts(&req.target)),
            (Some(a), Some(b)) if a < b) {
            return Err(invalid("仅支持升级到 Codeg 配套的更高 ACP 版本"));
        }
        Ok(req)
    }

    pub(super) async fn install(&self, codeg: &Codeg) -> Result<(), &'static str> {
        let rows = read(Some(codeg), "acp_list_agents").await;
        let (installed, target) = adapter(&rows, &self.agent);
        let detect = || codeg.call("acp_detect_agent_local_version", json!({"agentType":self.agent}));
        if target.as_ref() != Some(&self.target) || installed.as_ref() != Some(&self.current)
            || detect().await.ok().as_ref().and_then(version) != Some(&self.current) {
            return Err("当前版本或配套版本已变化，或无法核实。请刷新后检查。");
        }
        let command = if self.agent == "antigravity" { "acp_download_agent_binary" } else { "acp_prepare_npx_agent" };
        // Never accept a package, URL or user-specified version override.
        let body = json!({"agentType":self.agent, "taskId":uuid::Uuid::new_v4().to_string()});
        codeg.call_with_timeout(command, body, Duration::from_secs(480)).await
            .map_err(|_| "安装未确认，请在 Codeg 检查进度后刷新。")?;
        if detect().await.ok().as_ref().and_then(version) != Some(&self.target) {
            return Err("安装后未检测到配套版本，请在 Codeg 中检查。");
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Updates(Arc<Mutex<Value>>);

impl Updates {
    pub fn status(&self) -> Value { self.0.lock().unwrap().clone() }

    pub fn start(&self, cross: Arc<Cross>, body: Value) -> Result<Value, HallError> {
        let req = Request::parse(body)?;
        if cross.codeg.is_none() { return Err(invalid("未连接 Codeg")); }
        let mut state = self.0.lock().unwrap();
        if state["running"] == true { return Err(invalid("本堂已有升级正在进行")); }
        *state = json!({"agent":req.agent,"target":req.target,"running":true});
        let updates = self.clone();
        tokio::spawn(async move {
            let error = req.install(cross.codeg.as_ref().unwrap()).await.err();
            let mut state = updates.0.lock().unwrap();
            state["running"] = json!(false);
            state["error"] = json!(error);
        });
        Ok(state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    #[test]
    fn only_version_numbers_leave_the_probe() {
        for (text, expected) in [
            ("codex-cli 0.178.0", "0.178.0"), ("2.1.348 (Claude Code)", "2.1.348"),
            ("1.5.31\nother output", "1.5.31"),
        ] {
            assert_eq!(cli_version(text.as_bytes()), Some(expected.into()));
        }
        assert_eq!(cli_version(b"error: private"), None);
        assert_eq!(version(&json!("1.2.3/path")), None);
        let rows = json!([{"agent_type":"codex","installed_version":"2.15.0","registry_version":"2.16.0","config":"private"}]);
        assert_eq!(adapter(&rows, "codex"), (Some("2.15.0".into()), Some("2.16.0".into())));
        assert_eq!(adapter(&rows, "claude_code"), (None, None));
    }

    #[test]
    fn rejects_downgrades_unknown_agents_and_overrides() {
        for body in [
            json!({"agent":"codex","current":"2.10.0","target":"2.9.0"}),
            json!({"agent":"codex","current":"2.9.0","target":"2.9.0"}),
            json!({"agent":"unknown","current":"2.9.0","target":"2.10.0"}),
            json!({"agent":"codex","current":"2.9.0","target":"2.10.0","command":"override"}),
        ] {
            assert!(Request::parse(body).is_err());
        }
    }

    #[tokio::test]
    async fn uses_the_selected_codeg_pin_and_verifies_after_install() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for agent in AGENTS {
            let done = Arc::new(AtomicBool::new(false));
            let detected = done.clone();
            let installed = done.clone();
            let path = if agent == "antigravity" { "/api/acp_download_agent_binary" } else { "/api/acp_prepare_npx_agent" };
            let app = Router::new()
                .route("/api/acp_list_agents", post(move || async move {
                    Json(json!([{"agent_type":agent,"installed_version":"2.9.0","registry_version":"2.10.0"}]))
                }))
                .route("/api/acp_detect_agent_local_version", post(move |Json(b): Json<Value>| async move {
                    assert_eq!(b["agentType"], agent);
                    Json(json!(if detected.load(Ordering::SeqCst) { "2.10.0" } else { "2.9.0" }))
                }))
                .route(path, post(move |Json(b): Json<Value>| async move {
                    assert_eq!(b["agentType"], agent);
                    assert!(b.get("version").is_none());
                    assert!(b["taskId"].is_string());
                    installed.store(true, Ordering::SeqCst);
                    Json(Value::Null)
                }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let codeg = Codeg::new(&format!("http://{}", listener.local_addr().unwrap()), "fixture");
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut req = Request::parse(json!({"agent":agent,"current":"2.9.0","target":"2.11.0"})).unwrap();
            assert!(req.install(&codeg).await.is_err());
            assert!(!done.load(Ordering::SeqCst));
            req.target = "2.10.0".into();
            req.install(&codeg).await.unwrap();
            assert!(done.load(Ordering::SeqCst));
        }
    }
}
