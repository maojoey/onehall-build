//! onehall-server: the domain API plus the execution layer, on loopback.
//!
//! ```text
//! onehall-server --data-dir DIR [--port N] [--hall-name NAME --role hq|branch]
//!                [--mcp-bin PATH] [--web-dir DIR] [--codeg-url URL]
//!                [--branch-domain DOMAIN] [--host IP [--allow-any-host]]
//! ```
//! `--web-dir` serves the built web app at `/_hall/`. A branch with
//! `--codeg-url` (and `ONEHALL_CODEG_TOKEN` in the environment) lets the
//! headquarters show its stock Codeg web server through the relay.
//! Binds `127.0.0.1` by default (port 47100); `--host IP` / `ONEHALL_HOST`
//! picks another address, and `0.0.0.0` / `::` also need `--allow-any-host`. The bearer token is read from
//! `ONEHALL_TOKEN`, or generated and written to `DIR/server-token` (owner-only
//! on Unix) on first start; it is never printed. Its own data directory: it
//! never reads another OneHall or Codeg installation's.
mod cross_api;
mod files_api;
mod gateway;
mod hub;
mod listen;
mod maintenance;
mod session;
mod versions;
mod release;
mod web;
mod web_identity;

#[cfg(test)]
mod bridge_tests;
#[cfg(test)]
mod gateway_tests;

use onehall_core::{
    api::{authenticated, AppState},
    branches::grant,
    cross::{engine::Engine, runner::ControllerRunner},
    tasks::runtime::{admission::Gate, Controller},
};
use onehall_exec::{acp::client::McpStdio, runtime::{ExecRuntime, McpFactory}};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

fn arg(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name)?;
    if at + 1 >= args.len() {
        eprintln!("{name} needs a value");
        std::process::exit(2);
    }
    let v = args.remove(at + 1);
    args.remove(at);
    Some(v)
}

fn take_flag(args: &mut Vec<String>, name: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != name);
    args.len() != before
}

fn token(data_dir: &std::path::Path) -> std::io::Result<String> {
    if let Ok(t) = std::env::var("ONEHALL_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t);
        }
    }
    let file = data_dir.join("server-token");
    if let Ok(t) = std::fs::read_to_string(&file) {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_owned());
        }
    }
    let t = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    std::fs::write(&file, &t)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(t)
}

#[tokio::main]
async fn main() {
    // Warnings, plus the run stage timings and what happens to interrupted runs.
    // `ONEHALL_LOG` takes the usual filter syntax.
    let filter = tracing_subscriber::EnvFilter::try_from_env("ONEHALL_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,onehall_core::tasks::runtime=info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).init();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("onehall-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let Some(data_dir) = arg(&mut args, "--data-dir").map(PathBuf::from) else {
        eprintln!("usage: onehall-server --data-dir DIR [--port N]");
        std::process::exit(2);
    };
    let allow_any = take_flag(&mut args, "--allow-any-host");
    let host = arg(&mut args, "--host").or_else(|| std::env::var("ONEHALL_HOST").ok());
    let ip = match listen::resolve_host(host.as_deref(), allow_any) {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("onehall-server: {e}");
            std::process::exit(2);
        }
    };
    let port: u16 = arg(&mut args, "--port").and_then(|p| p.parse().ok()).unwrap_or(47100);
    let identity = arg(&mut args, "--hall-name").map(|n| (n, arg(&mut args, "--role").unwrap_or_else(|| "branch".into())));
    let mcp_bin = arg(&mut args, "--mcp-bin").map(PathBuf::from).or_else(|| std::env::var("ONEHALL_MCP_BIN").ok().map(PathBuf::from));
    let branch_domain = arg(&mut args, "--branch-domain");
    let hosts_file = arg(&mut args, "--browser-hosts").or_else(|| std::env::var("ONEHALL_BROWSER_HOSTS").ok());
    if branch_domain.is_some() && hosts_file.is_some() {
        eprintln!("--branch-domain and --browser-hosts cannot be combined");
        std::process::exit(2);
    }
    let selector = match (hosts_file, branch_domain) {
        (Some(file), _) => match web::browser_hosts(std::path::Path::new(&file)) {
            Ok(selector) => selector,
            Err(message) => { eprintln!("{message}"); std::process::exit(2); }
        },
        (_, Some(base)) => web::Selector::Subdomain { base },
        _ => web::Selector::Cookie,
    };
    let opts = Options {
        web_dir: arg(&mut args, "--web-dir").map(PathBuf::from).or_else(|| std::env::var("ONEHALL_WEB_DIR").ok().map(PathBuf::from)),
        codeg_url: arg(&mut args, "--codeg-url"),
        selector,
    };
    if let Err(e) = run(data_dir, SocketAddr::new(ip, port), identity, mcp_bin, opts).await {
        eprintln!("onehall-server: {e}");
        std::process::exit(1);
    }
}

struct Options {
    web_dir: Option<PathBuf>,
    /// The stock Codeg web server beside this branch; its token comes from
    /// `ONEHALL_CODEG_TOKEN` and is never sent to a browser.
    codeg_url: Option<String>,
    selector: web::Selector,
}

async fn run(
    data_dir: PathBuf,
    addr: SocketAddr,
    identity: Option<(String, String)>,
    mcp_bin: Option<PathBuf>,
    opts: Options,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(&data_dir)?;
    let db = onehall_store::Database::open(&data_dir).await?;
    let maintenance = Arc::new(maintenance::Maintenance::new(data_dir.with_file_name("update.lock")));
    let gate = Arc::new(Gate::default());
    let tokens = Arc::new(cross_api::RunTokens::default());
    let mcp = mcp_factory(tokens.clone(), mcp_bin, listen::child_url(addr));
    let runtime = ExecRuntime::new(db.conn.clone(), data_dir.clone(), gate.clone(), mcp);
    let control = Controller::new(db.conn.clone(), runtime.clone(), gate, runtime)?;
    control.spawn_background();
    {
        let (db, control, maintenance) = (db.conn.clone(), control.clone(), maintenance.clone());
        tokio::spawn(async move {
            loop {
                if let Some(_activity) = maintenance.activity().await {
                    if let Err(error) = grant::tick(&db, control.as_ref()).await {
                        tracing::warn!("[hall] intake rule worker: {}", error.message);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }
    let token = token(&data_dir)?;

    // Cross-hall work: identity, link, queue.
    // The command-line name is only the first identity: once the hall has one
    // (for instance the name a join code gave it) a restart keeps it.
    if let Some((name, role)) = identity {
        cross_api::startup_identity(&db.conn, &name, &role).await?;
    }
    let hub = hub::Hub::new(db.conn.clone());
    hub.attach_maintenance(maintenance.clone());
    let engine = Engine::new(db.conn.clone(), ControllerRunner::new(control.clone()), hub.clone(), data_dir.clone());
    hub.attach(engine.clone());
    // Work that was running when the last process ended is interrupted, not rerun.
    let interrupted = engine.recover().await?;
    if interrupted > 0 {
        println!("marked {interrupted} interrupted cross-hall item(s)");
    }
    hub.spawn_client();
    {
        let (engine, tokens, db, maintenance) = (engine.clone(), tokens.clone(), db.conn.clone(), maintenance.clone());
        tokio::spawn(async move {
            let mut n = 0u32;
            loop {
                if let Some(_activity) = maintenance.activity().await {
                    if let Err(e) = engine.tick().await {
                        tracing::warn!("cross tick: {}", e.message);
                    }
                }
                n += 1;
                if n.is_multiple_of(20) {
                    for task in tokens.tasks() {
                        let live = onehall_core::tasks::get_task(&db, task.clone())
                            .await
                            .map(|t| matches!(t.task.status.as_str(), "running" | "awaiting_permission"))
                            .unwrap_or(false);
                        if !live {
                            tokens.forget_task(&task);
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    }
    let codeg_token = std::env::var("ONEHALL_CODEG_TOKEN").unwrap_or_default();
    let cross = Arc::new(cross_api::Cross {
        hub: hub.clone(),
        engine,
        db: db.conn.clone(),
        tokens,
        data_dir: data_dir.clone(),
        codeg: opts.codeg_url.as_deref().map(|u| onehall_core::codeg::Codeg::new(u, &codeg_token)),
        control: Some(control.clone()),
    });
    let update_routes = maintenance::routes(maintenance.clone(), db.conn.clone(), control.clone(), hub.clone(), token.clone());
    let state = Arc::new(AppState::new(db, data_dir).with_control(Some(control)));
    let dbc = state.db.conn.clone();
    // This hall's own API, as the owner: what a browser reaches through the
    // gateway, and what the headquarters reaches on a branch.
    let own_api = authenticated(state, token.clone())
        .merge(cross_api::routes(cross.clone(), token.clone()))
        .merge(files_api::routes(cross, token.clone()))
        .layer(axum::middleware::from_fn_with_state(maintenance, maintenance::gate));
    let codeg = match opts.codeg_url {
        Some(u) => Some(gateway::Codeg { base: url::Url::parse(&u)?, token: codeg_token }),
        None => None,
    };
    let gateway = gateway::Gateway::new(hub.clone(), token.clone(), codeg);
    gateway.set_local(own_api.clone());
    hub.attach_gateway(gateway.clone());
    let web = Arc::new(web::WebState {
        sessions: session::Sessions::default(),
        token,
        gateway,
        hub: hub.clone(),
        db: dbc,
        selector: opts.selector,
        browser_handoff: std::env::var("ONEHALL_BROWSER_HANDOFF").as_deref() == Ok("1"),
        local_sign_in: addr.ip().is_loopback() && std::env::var("ONEHALL_LOCAL_SIGN_IN").as_deref() == Ok("1"),
        web_dir: opts.web_dir,
    });
    onehall_core::tasks::runtime::control_api::set_own_address(addr.ip());
    let app = own_api
        .merge(update_routes)
        .merge(
            axum::Router::new()
                .route("/relay/ws", axum::routing::get(hub::relay_ws))
                .layer(axum::Extension(hub)),
        )
        .merge(web::routes(web.clone()))
        .layer(axum::middleware::from_fn_with_state(web, web::codeg_gate));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("onehall-server listening on http://{addr}");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

/// The `onehall` MCP server every run gets: `onehall-mcp` next to this binary
/// (or `--mcp-bin`), told where the server is and given this run's token.
fn mcp_factory(tokens: Arc<cross_api::RunTokens>, bin: Option<PathBuf>, url: String) -> Option<McpFactory> {
    let bin = bin.or_else(|| {
        let sibling = std::env::current_exe().ok()?.parent()?.join("onehall-mcp");
        sibling.is_file().then_some(sibling)
    })?;
    Some(Arc::new(move |_run: &str, plan: &onehall_core::tasks::runtime::RunPlan| {
        let token = tokens.mint(cross_api::RunCtx {
            task_id: plan.task_id().to_owned(),
            member_id: plan.member_id().to_owned(),
            cwd: PathBuf::from(plan.cwd()),
        });
        vec![McpStdio {
            name: "onehall".into(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![],
            env: vec![
                ("ONEHALL_MCP_URL".into(), url.clone()),
                ("ONEHALL_MCP_TOKEN".into(), token),
            ],
        }]
    }))
}
