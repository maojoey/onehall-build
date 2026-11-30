//! `onehall codeg register|unregister|status`: put `onehall-mcp` into a stock
//! Codeg so its Claude and Codex agents get the hall tools (see
//! `onehall_core::codeg`). Codeg writes the entry into the agents' own config
//! files, so run this only when that is wanted.
use crate::{take_flag, usage};
use onehall_core::codeg::{self, Codeg, State};
use std::path::{Path, PathBuf};

const DEFAULT_CODEG: &str = "http://127.0.0.1:3080";
const DEFAULT_ONEHALL: &str = "http://127.0.0.1:47100";

/// `onehall-mcp` beside this executable, unless `--mcp-bin` says otherwise.
fn mcp_bin(flag: Option<String>) -> Result<PathBuf, String> {
    let path = match flag.or_else(|| std::env::var("ONEHALL_MCP_BIN").ok()) {
        Some(p) => PathBuf::from(p),
        None => std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("onehall-mcp")))
            .ok_or("cannot find onehall-mcp; pass --mcp-bin")?,
    };
    let path = path.canonicalize().map_err(|_| format!("onehall-mcp not found at {}; pass --mcp-bin", path.display()))?;
    Ok(path)
}

fn codeg_token(file: Option<String>) -> Result<String, String> {
    let token = match file {
        Some(f) => std::fs::read_to_string(&f).map_err(|e| format!("cannot read {f}: {e}"))?,
        None => std::env::var("ONEHALL_CODEG_TOKEN").map_err(|_| "the Codeg token was not found: set ONEHALL_CODEG_TOKEN or pass --codeg-token-file (or start the Web service in Codeg: 设置 → Web 服务)")?,
    };
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err("the Codeg token is empty".into());
    }
    Ok(token)
}

fn describe(state: &State) -> String {
    match state {
        State::NotRegistered => "not registered".into(),
        State::Registered { apps } => format!("registered on {}", apps.join(", ")),
        State::Different { apps, why } => format!("registered differently ({why}; on {}); run register to repair", apps.join(", ")),
    }
}

/// The official Codeg desktop (or a server) keeps its Web service port and
/// token in its own database (`app_metadata`). Read them, read-only, so no
/// flags are needed. Returns `(url, token)`; the token is never printed.
pub async fn discover(app_dir: &Path) -> Result<(String, String), String> {
    let db_path = app_dir.join("codeg.db");
    if !db_path.is_file() {
        return Err(format!("no Codeg data at {}", app_dir.display()));
    }
    let db = crate::desktop::open(&db_path, false).await?;
    let get = |key: &'static str| {
        let db = &db;
        async move { crate::desktop::scalar(db, &format!("SELECT value FROM app_metadata WHERE key='{key}'")).await.ok().filter(|v| !v.trim().is_empty()) }
    };
    let (Some(token), Some(port)) = (get("web_service_token").await, get("web_service_port").await) else {
        return Err("Codeg has not been used with its Web service yet".into());
    };
    port.trim().parse::<u16>().map_err(|_| "Codeg's saved Web service port is not a number".to_owned())?;
    Ok((format!("http://127.0.0.1:{}", port.trim()), token.trim().to_owned()))
}

const NOT_RUNNING: &str = "Codeg 的 Web 服务没有开。请在 Codeg 里：设置 → Web 服务 → 监听范围选“仅本机” → 启动 Web 服务，然后重新运行这条命令。";

pub async fn run(mut args: Vec<String>, data_dir: Option<PathBuf>) -> i32 {
    let app_dir = take_flag(&mut args, "--codeg-data-dir").map(PathBuf::from).or_else(|| std::env::var_os("CODEG_DATA_DIR").map(PathBuf::from)).unwrap_or_else(crate::desktop::default_app_dir);
    let explicit_url = take_flag(&mut args, "--codeg-url").or_else(|| std::env::var("ONEHALL_CODEG_URL").ok());
    let mut codeg_url = explicit_url.clone().unwrap_or_else(|| DEFAULT_CODEG.into());
    // The installed service's own address, when there is one.
    let installed = crate::layout::Layout::default().config().ok().map(|c| c.local_url());
    let onehall_url = take_flag(&mut args, "--onehall-url").or(installed).unwrap_or_else(|| DEFAULT_ONEHALL.into());
    let mcp = take_flag(&mut args, "--mcp-bin");
    let token_file = take_flag(&mut args, "--codeg-token-file");
    let Some(action) = args.first().cloned() else { usage() };
    let Some(data_dir) = data_dir else { usage() };
    // No token given: take the port and token of the local Codeg.
    let mut found_token: Option<String> = None;
    if token_file.is_none() && std::env::var("ONEHALL_CODEG_TOKEN").is_err() {
        match discover(&app_dir).await {
            Ok((url, token)) => {
                if explicit_url.is_none() {
                    codeg_url = url;
                }
                found_token = Some(token);
            }
            Err(e) => eprintln!("({e})"),
        }
    }
    if let Some(t) = found_token {
        // Handed over in the environment of this process only.
        std::env::set_var("ONEHALL_CODEG_TOKEN", t);
    }
    match go(&action, &data_dir, &codeg_url, &onehall_url, mcp, token_file).await {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn go(action: &str, data_dir: &Path, codeg_url: &str, onehall_url: &str, mcp: Option<String>, token_file: Option<String>) -> Result<String, String> {
    let api = Codeg::new(codeg_url, &codeg_token(token_file)?);
    // A closed port is the usual case: say what to click.
    if reqwest::Client::new().get(codeg_url).timeout(std::time::Duration::from_secs(4)).send().await.is_err() {
        return Err(NOT_RUNNING.into());
    }
    match action {
        "register" => {
            let token = codeg::bridge_token(data_dir).map_err(|e| format!("cannot write the bridge token: {e}"))?;
            let spec = codeg::spec(&mcp_bin(mcp)?, onehall_url, &token);
            let (before, after) = api.register(&spec).await?;
            Ok(match before {
                State::Registered { .. } => format!("already done: {}", describe(&after)),
                _ => format!("done: {}", describe(&after)),
            })
        }
        "status" => {
            // The expected spec only needs the real token to compare it.
            let token = codeg::read_bridge_token(data_dir).unwrap_or_default();
            let spec = codeg::spec(&mcp_bin(mcp)?, onehall_url, &token);
            Ok(describe(&api.status(&spec).await?))
        }
        "unregister" => {
            let removed = api.unregister().await?;
            // The token goes with the registration, so a copy left in an agent's file stops working.
            codeg::revoke_bridge_token(data_dir).map_err(|e| format!("cannot remove the bridge token: {e}"))?;
            Ok(if removed { "removed from every agent".into() } else { "was not registered".into() })
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    #[tokio::test]
    async fn the_web_service_port_and_token_are_read_from_codegs_database() {
        let dir = tempfile::tempdir().unwrap();
        assert!(discover(dir.path()).await.unwrap_err().contains("no Codeg data"));
        let path = dir.path().join("codeg.db");
        std::fs::File::create(&path).unwrap();
        let db = crate::desktop::open(&path, true).await.unwrap();
        for s in [
            "CREATE TABLE app_metadata (id integer PRIMARY KEY, key varchar NOT NULL, value varchar NOT NULL)",
            "INSERT INTO app_metadata(key,value) VALUES ('theme','dark')",
        ] {
            db.execute(Statement::from_string(DbBackend::Sqlite, s.to_owned())).await.unwrap();
        }
        assert!(discover(dir.path()).await.unwrap_err().contains("Web service"));
        for s in ["INSERT INTO app_metadata(key,value) VALUES ('web_service_token','tok'),('web_service_port','3090')"] {
            db.execute(Statement::from_string(DbBackend::Sqlite, s.to_owned())).await.unwrap();
        }
        assert_eq!(discover(dir.path()).await.unwrap(), ("http://127.0.0.1:3090".to_owned(), "tok".to_owned()));
    }
}
