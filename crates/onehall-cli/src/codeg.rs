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
        None => std::env::var("ONEHALL_CODEG_TOKEN").map_err(|_| "the Codeg token is not given: set ONEHALL_CODEG_TOKEN or pass --codeg-token-file")?,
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

pub async fn run(mut args: Vec<String>, data_dir: Option<PathBuf>) -> i32 {
    let codeg_url = take_flag(&mut args, "--codeg-url").or_else(|| std::env::var("ONEHALL_CODEG_URL").ok()).unwrap_or_else(|| DEFAULT_CODEG.into());
    // The installed service's own address, when there is one.
    let installed = crate::layout::Layout::default().config().ok().map(|c| c.local_url());
    let onehall_url = take_flag(&mut args, "--onehall-url").or(installed).unwrap_or_else(|| DEFAULT_ONEHALL.into());
    let mcp = take_flag(&mut args, "--mcp-bin");
    let token_file = take_flag(&mut args, "--codeg-token-file");
    let Some(action) = args.first().cloned() else { usage() };
    let Some(data_dir) = data_dir else { usage() };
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
