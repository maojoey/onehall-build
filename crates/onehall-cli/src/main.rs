//! `onehall` command line.
//!
//! ```text
//! onehall adapters install [claude|codex|all] --data-dir DIR [--version X.Y.Z]
//! onehall adapters status --data-dir DIR
//! onehall adapters rollback <claude|codex> --data-dir DIR
//! onehall import <old-db-path> --data-dir DIR
//! onehall codeg register|unregister|status --data-dir DIR [--codeg-url URL] [--onehall-url URL] [--mcp-bin PATH] [--codeg-token-file F]
//! onehall run --engine E --tier T --cwd DIR --data-dir DIR --prompt TEXT   (see run.rs)
//! ```
mod codeg;
mod run;

use onehall_exec::adapters::{cli::AdapterKind, store};
use std::path::PathBuf;

pub fn usage() -> ! {
    eprintln!(
        "usage:\n  onehall adapters install [claude|codex|all] --data-dir DIR [--version X.Y.Z]\n  onehall adapters status --data-dir DIR\n  onehall adapters rollback <claude|codex> --data-dir DIR\n  onehall import <old-db-path> --data-dir DIR\n  onehall codeg register|unregister|status --data-dir DIR [--codeg-url URL] [--onehall-url URL] [--mcp-bin PATH] [--codeg-token-file FILE]\n    (the Codeg token comes from ONEHALL_CODEG_TOKEN or the token file)"
    );
    std::process::exit(2)
}

/// `--name value` anywhere in `args`; removes both.
pub fn take_flag(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name)?;
    if at + 1 >= args.len() {
        usage();
    }
    let value = args.remove(at + 1);
    args.remove(at);
    Some(value)
}

fn kinds(which: &str) -> Vec<AdapterKind> {
    match which {
        "claude" => vec![AdapterKind::Claude],
        "codex" => vec![AdapterKind::Codex],
        "all" => vec![AdapterKind::Claude, AdapterKind::Codex],
        _ => usage(),
    }
}

#[tokio::main]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let data_dir = take_flag(&mut args, "--data-dir").map(PathBuf::from);
    let version = take_flag(&mut args, "--version");
    let code = match args.first().map(String::as_str) {
        Some("adapters") => adapters(&args[1..], data_dir, version).await,
        Some("import") => import(&args[1..], data_dir).await,
        Some("codeg") => codeg::run(args[1..].to_vec(), data_dir).await,
        Some("run") => run::run(args[1..].to_vec(), data_dir).await,
        _ => usage(),
    };
    std::process::exit(code);
}

async fn adapters(args: &[String], data_dir: Option<PathBuf>, version: Option<String>) -> i32 {
    let Some(data_dir) = data_dir else { usage() };
    let root = store::default_root(&data_dir);
    match args.first().map(String::as_str) {
        Some("install") => {
            let which = args.get(1).map(String::as_str).unwrap_or("all");
            let mut failed = false;
            for kind in kinds(which) {
                match store::upgrade(&root, kind, version.as_deref()).await {
                    Ok(done) => println!(
                        "{}: {} active (previous {:?}); probe: {}",
                        kind.package_name(),
                        done.version,
                        done.previous,
                        done.probe.detail
                    ),
                    Err(e) => {
                        eprintln!("{}: {e}", kind.package_name());
                        failed = true;
                    }
                }
            }
            i32::from(failed)
        }
        Some("status") => {
            for kind in kinds("all") {
                let runtime = onehall_exec::adapters::cli::installed_adapter(&root, kind);
                let status = store::status(&root, kind, runtime.as_ref());
                println!("{}: {}", kind.package_name(), serde_json::to_string(&status).unwrap_or_default());
            }
            0
        }
        Some("rollback") => match args.get(1).map(|w| kinds(w)) {
            Some(list) if list.len() == 1 => match store::rollback(&root, list[0]) {
                Ok(v) => {
                    println!("{}: now {v}", list[0].package_name());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            },
            _ => usage(),
        },
        _ => usage(),
    }
}

/// Copy the legacy hall data into a new database under `--data-dir`. The old
/// file is opened read-only and never changed. Refuses a target that already
/// has data (the importer's own rule) and a target that is the old file.
async fn import(args: &[String], data_dir: Option<PathBuf>) -> i32 {
    let (Some(old), Some(data_dir)) = (args.first(), data_dir) else { usage() };
    let old = PathBuf::from(old);
    let target = data_dir.join("onehall.db");
    if let (Ok(a), Ok(b)) = (old.canonicalize(), target.canonicalize()) {
        if a == b {
            eprintln!("the old database and the new one are the same file");
            return 1;
        }
    }
    let db = match onehall_store::Database::open(&data_dir).await {
        Ok(db) => db,
        Err(e) => {
            eprintln!("cannot open the new database: {e}");
            return 1;
        }
    };
    match onehall_core::legacy::import(&old, &db).await {
        Ok(report) => {
            for t in &report.tables {
                println!("{}: {} -> {}", t.table, t.legacy_rows, t.imported_rows);
            }
            for c in &report.dropped_columns {
                println!("not kept: {c}");
            }
            for c in &report.conversions {
                println!("converted: {c}");
            }
            0
        }
        Err(e) => {
            eprintln!("import failed: {e}");
            1
        }
    }
}
