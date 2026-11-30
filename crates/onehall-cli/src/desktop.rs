//! `onehall desktop-switch`: move one machine from the OneHall 0.40.1 desktop
//! to the official Codeg desktop without hand-run SQL.
//!
//! Steps: refuse while a desktop runs; copy the whole `app.codeg` folder
//! (the only way back); import the `hall_*` data into this OneHall from the
//! copy; clean the original database in one transaction (plan B: no
//! `onehall_%` migration rows, no `hall.%` settings, no `hall_*` tables) and
//! check its integrity; print how to roll back. `--fresh` renames the folder
//! aside instead of cleaning it. `--check` only reads and reports.
use crate::{layout::Layout, service, take_flag};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use std::path::{Path, PathBuf};

const DB_FILE: &str = "codeg.db";
const CACHES: [&str; 2] = ["acp-binaries", "browser-profiles"];

pub fn default_app_dir() -> PathBuf {
    if cfg!(windows) {
        dirs::config_dir().unwrap_or_default().join("app.codeg")
    } else if cfg!(target_os = "macos") {
        dirs::home_dir().unwrap_or_default().join("Library/Application Support/app.codeg")
    } else {
        dirs::data_dir().unwrap_or_default().join("app.codeg")
    }
}

/// Process names that mean a desktop (or a server) owns the folder.
pub fn blocking(procs: &[(u32, String)], own_root: &Path) -> Vec<String> {
    procs
        .iter()
        .filter(|(pid, path)| {
            *pid != std::process::id() && !Path::new(path).starts_with(own_root) && {
                let file = path.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase();
                let stem = file.strip_suffix(".exe").unwrap_or(&file).to_owned();
                let in_desktop_bundle = path.contains("OneHall.app/Contents/MacOS/") && !stem.starts_with("codeg-mcp") && !stem.starts_with("codeg-cli");
                stem == "codeg" || stem == "codeg-server" || in_desktop_bundle
            }
        })
        .map(|(pid, path)| format!("{path} (pid {pid})"))
        .collect()
}

fn running_processes() -> Vec<(u32, String)> {
    let out = if cfg!(windows) {
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", "Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Path } | ForEach-Object { \"$($_.Id)`t$($_.Path)\" }"])
            .output()
    } else {
        std::process::Command::new("ps").args(["-axo", "pid=,comm="]).output()
    };
    let Ok(out) = out else { return vec![] };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let (pid, path) = if cfg!(windows) { l.split_once('\t')? } else { l.split_once(' ')? };
            Some((pid.trim().parse().ok()?, path.trim().to_owned()))
        })
        .collect()
}

fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn copy_tree(from: &Path, to: &Path, skip: &[&str], top: bool) -> std::io::Result<u64> {
    std::fs::create_dir_all(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if top && skip.iter().any(|s| name == *s) {
            continue;
        }
        let dest = to.join(&name);
        let ft = e.file_type()?;
        if ft.is_symlink() {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(std::fs::read_link(e.path())?, &dest)?;
                n += 1;
            }
        } else if ft.is_dir() {
            n += copy_tree(&e.path(), &dest, skip, false)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
            n += 1;
        }
    }
    Ok(n)
}

pub(crate) async fn open(path: &Path, writable: bool) -> Result<DatabaseConnection, String> {
    let u = url::Url::from_file_path(path).map_err(|_| format!("bad path {}", path.display()))?;
    let mut o = ConnectOptions::new(format!("sqlite://{}?mode={}", u.path(), if writable { "rw" } else { "ro" }));
    o.max_connections(1).sqlx_logging(false);
    Database::connect(o).await.map_err(|e| format!("cannot open {}: {e}", path.display()))
}

pub(crate) async fn scalar(db: &DatabaseConnection, sql: &str) -> Result<String, String> {
    let row = db.query_one(Statement::from_string(DbBackend::Sqlite, sql.to_owned())).await.map_err(|e| e.to_string())?;
    let row = row.ok_or("no row")?;
    row.try_get_by_index::<String>(0).or_else(|_| row.try_get_by_index::<i64>(0).map(|n| n.to_string())).map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq)]
pub struct Counts {
    pub migrations: i64,
    pub settings: i64,
    pub tables: i64,
}

pub async fn counts(db: &DatabaseConnection) -> Result<Counts, String> {
    let n = |s: String| s.parse::<i64>().unwrap_or(0);
    Ok(Counts {
        migrations: n(scalar(db, "SELECT count(*) FROM seaql_migrations WHERE version LIKE 'onehall\\_%' ESCAPE '\\'").await?),
        settings: n(scalar(db, "SELECT count(*) FROM app_metadata WHERE key LIKE 'hall.%'").await.unwrap_or_default()),
        tables: n(scalar(db, "SELECT count(*) FROM sqlite_master WHERE type='table' AND name LIKE 'hall\\_%' ESCAPE '\\'").await?),
    })
}

/// Plan B on a database that nothing else has open.
pub async fn clean(db: &DatabaseConnection) -> Result<Counts, String> {
    let ex = |s: &str| db.execute(Statement::from_string(DbBackend::Sqlite, s.to_owned()));
    let _ = ex("PRAGMA wal_checkpoint(TRUNCATE)").await;
    ex("PRAGMA foreign_keys=OFF").await.map_err(|e| e.to_string())?;
    let before = counts(db).await?;
    let tables: Vec<String> = db
        .query_all(Statement::from_string(DbBackend::Sqlite, "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'hall\\_%' ESCAPE '\\'".to_owned()))
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .filter_map(|r| r.try_get_by_index::<String>(0).ok())
        .collect();
    ex("BEGIN IMMEDIATE").await.map_err(|e| e.to_string())?;
    let work = async {
        ex("DELETE FROM seaql_migrations WHERE version LIKE 'onehall\\_%' ESCAPE '\\'").await.map_err(|e| e.to_string())?;
        let _ = ex("DELETE FROM app_metadata WHERE key LIKE 'hall.%'").await;
        for t in &tables {
            ex(&format!("DROP TABLE IF EXISTS \"{}\"", t.replace('"', "\"\""))).await.map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    };
    match work.await {
        Ok(()) => {
            ex("COMMIT").await.map_err(|e| e.to_string())?;
        }
        Err(e) => {
            let _ = ex("ROLLBACK").await;
            return Err(format!("cleaning failed, nothing was changed: {e}"));
        }
    }
    let ok = scalar(db, "PRAGMA integrity_check").await?;
    if ok != "ok" {
        return Err(format!("the integrity check says: {ok}"));
    }
    let _ = ex("PRAGMA wal_checkpoint(TRUNCATE)").await;
    Ok(before)
}

pub async fn run(mut args: Vec<String>, data_dir: Option<PathBuf>) -> i32 {
    match go(&mut args, data_dir).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn go(args: &mut Vec<String>, data_dir: Option<PathBuf>) -> Result<(), String> {
    let app = take_flag(args, "--dir").map(PathBuf::from).unwrap_or_else(default_app_dir);
    let backup_dir = take_flag(args, "--backup-dir").map(PathBuf::from);
    let skip_caches = service::take_bool(args, "--skip-caches");
    let fresh = service::take_bool(args, "--fresh");
    let check = service::take_bool(args, "--check");
    let skip_import = service::take_bool(args, "--skip-import");
    if let Some(x) = args.first() {
        return Err(format!("unknown argument {x}"));
    }
    let db_path = app.join(DB_FILE);
    if !db_path.is_file() {
        return Err(format!("{} not found: this machine has no desktop data at {}", DB_FILE, app.display()));
    }
    let layout = Layout::default();
    // A folder other than the real one (a test copy) is not held by the desktop.
    let real = app.canonicalize().ok() == default_app_dir().canonicalize().ok();
    let busy = if real { blocking(&running_processes(), &layout.root) } else { vec![] };
    if !busy.is_empty() {
        return Err(format!("quit the desktop first (also from the tray / task bar). Still running:\n  {}", busy.join("\n  ")));
    }
    println!("data folder: {}", app.display());
    if check {
        let c = counts(&open(&db_path, false).await?).await?;
        println!("OneHall rows in the database: {} migrations, {} settings, {} hall_* tables (nothing changed)", c.migrations, c.settings, c.tables);
        return Ok(());
    }
    let ts = stamp();
    let parent = app.parent().ok_or("bad folder")?.to_path_buf();
    let name = app.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

    // 1. The copy that is the way back.
    let (copy, rollback) = if fresh {
        let aside = parent.join(format!("{name}.old-{ts}"));
        std::fs::rename(&app, &aside).map_err(|e| format!("cannot rename {} aside: {e}", app.display()))?;
        println!("renamed {} to {}", app.display(), aside.display());
        let steps = format!("quit Codeg, delete {} (if it exists), rename {} back to {}, reinstall OneHall 0.40.1", app.display(), aside.display(), app.display());
        (aside, steps)
    } else {
        let dest = backup_dir.unwrap_or_else(|| parent.clone()).join(format!("{name}.backup-{ts}"));
        if dest.exists() {
            return Err(format!("{} already exists", dest.display()));
        }
        let skip: &[&str] = if skip_caches { &CACHES } else { &[] };
        let t = std::time::Instant::now();
        let n = copy_tree(&app, &dest, skip, true).map_err(|e| format!("backup failed ({e}); nothing was changed, remove {} and try again", dest.display()))?;
        println!("backup: {n} files copied to {} ({:.1}s){}", dest.display(), t.elapsed().as_secs_f32(), if skip_caches { ", caches skipped" } else { "" });
        let steps = format!("quit Codeg, rename {} to {name}.broken, rename {} back to {}, reinstall OneHall 0.40.1 (the backup is a full copy)", app.display(), dest.display(), app.display());
        (dest, steps)
    };

    // 2. The hall data into this OneHall, read from the copy.
    let copy_db = copy.join(DB_FILE);
    if let Ok(db) = open(&copy_db, true).await {
        let _ = db.execute(Statement::from_string(DbBackend::Sqlite, "PRAGMA wal_checkpoint(TRUNCATE)".to_owned())).await;
    }
    if skip_import {
        println!("import skipped (--skip-import)");
    } else {
        let data = data_dir.unwrap_or_else(|| layout.data());
        let was_running = layout.config_file().is_file() && service::is_running(&layout);
        if was_running {
            service::stop(&layout)?;
        }
        println!("importing the hall data from the copy into {}", data.display());
        let code = crate::import_from(&copy_db, &data).await;
        if was_running {
            let _ = service::start(&layout);
        }
        if code != 0 {
            if fresh {
                println!("the import failed; to undo: {rollback}");
            }
            return Err("the import failed, so the desktop data was not cleaned. Fix the cause above (an old OneHall folder that already holds data is the usual one) and run this again".into());
        }
    }

    // 3. Clean the original (or leave the renamed one alone).
    if fresh {
        println!("fresh start: the official Codeg will create a new {} when it first starts", app.display());
    } else {
        let db = open(&db_path, true).await?;
        let before = clean(&db).await?;
        println!("cleaned: {} migrations, {} settings and {} hall_* tables removed; integrity check ok", before.migrations, before.settings, before.tables);
    }
    println!("\nrollback: {rollback}");
    println!("next: uninstall OneHall 0.40.1, install the official Codeg, then run `onehall codeg register`");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir.join("acp-binaries")).unwrap();
        std::fs::write(dir.join("acp-binaries/big"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join("keep.txt"), "x").unwrap();
        let path = dir.join(DB_FILE);
        let db = open_new(&path).await;
        for s in [
            "CREATE TABLE seaql_migrations (version varchar NOT NULL PRIMARY KEY, applied_at bigint NOT NULL)",
            "INSERT INTO seaql_migrations VALUES ('m20240101_000001_init',1),('onehall_m1',2),('onehall_m2',3)",
            "CREATE TABLE app_metadata (id integer PRIMARY KEY, key varchar NOT NULL, value varchar NOT NULL)",
            "INSERT INTO app_metadata(key,value) VALUES ('hall.settings','{}'),('theme','dark')",
            "CREATE TABLE folders (id integer PRIMARY KEY, name text)",
            "INSERT INTO folders(name) VALUES ('a'),('b')",
            "CREATE TABLE hall_member (id text PRIMARY KEY, folder_id integer REFERENCES folders(id))",
            "CREATE INDEX hall_member_idx ON hall_member(folder_id)",
            "CREATE TABLE hall_task (id text PRIMARY KEY, member text REFERENCES hall_member(id))",
            "INSERT INTO hall_member VALUES ('m',1)",
        ] {
            db.execute(Statement::from_string(DbBackend::Sqlite, s.to_owned())).await.unwrap();
        }
        path
    }

    async fn open_new(path: &Path) -> DatabaseConnection {
        std::fs::File::create(path).unwrap();
        open(path, true).await.unwrap()
    }

    #[tokio::test]
    async fn plan_b_removes_only_the_hall_rows_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path()).await;
        let db = open(&path, true).await.unwrap();
        let before = clean(&db).await.unwrap();
        assert_eq!(before, Counts { migrations: 2, settings: 1, tables: 2 });
        assert_eq!(counts(&db).await.unwrap(), Counts { migrations: 0, settings: 0, tables: 0 });
        assert_eq!(scalar(&db, "SELECT count(*) FROM seaql_migrations").await.unwrap(), "1");
        assert_eq!(scalar(&db, "SELECT count(*) FROM folders").await.unwrap(), "2");
        assert_eq!(scalar(&db, "SELECT value FROM app_metadata WHERE key='theme'").await.unwrap(), "dark");
        assert_eq!(scalar(&db, "SELECT count(*) FROM sqlite_master WHERE name LIKE 'hall%'").await.unwrap(), "0", "indexes go with their tables");
    }

    #[tokio::test]
    async fn check_mode_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path()).await;
        let before = std::fs::read(&path).unwrap();
        let c = counts(&open(&path, false).await.unwrap()).await.unwrap();
        assert_eq!(c.migrations, 2);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_backup_copies_everything_and_can_skip_the_caches() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.codeg");
        std::fs::create_dir_all(src.join("acp-binaries/x")).unwrap();
        std::fs::create_dir_all(src.join("logs")).unwrap();
        std::fs::write(src.join("acp-binaries/x/f"), "1").unwrap();
        std::fs::write(src.join("logs/l"), "2").unwrap();
        std::fs::write(src.join("codeg.db"), "3").unwrap();
        let full = dir.path().join("full");
        assert_eq!(copy_tree(&src, &full, &[], true).unwrap(), 3);
        let slim = dir.path().join("slim");
        assert_eq!(copy_tree(&src, &slim, &CACHES, true).unwrap(), 2);
        assert!(!slim.join("acp-binaries").exists() && slim.join("logs/l").is_file());
    }

    #[test]
    fn a_running_desktop_blocks_but_our_own_programs_do_not() {
        let root = Path::new("/home/u/OneHall Hall");
        let procs = vec![
            (10, "/Applications/OneHall.app/Contents/MacOS/codeg".to_owned()),
            (11, "/Applications/OneHall.app/Contents/MacOS/codeg-mcp".to_owned()),
            (12, "/home/u/OneHall Hall/bin/onehall-server".to_owned()),
            (13, "C:\\Program Files\\codeg\\codeg-server.exe".to_owned()),
            (14, "/usr/bin/vim".to_owned()),
        ];
        let b = blocking(&procs, root);
        assert_eq!(b.len(), 2, "{b:?}");
        assert!(b[0].contains("pid 10") && b[1].contains("pid 13"));
    }

    #[tokio::test]
    async fn a_missing_database_is_reported_and_nothing_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec!["--dir".to_owned(), dir.path().join("nope").to_string_lossy().into_owned(), "--check".into()];
        let e = go(&mut args, None).await.unwrap_err();
        assert!(e.contains("not found"));
        assert!(!dir.path().join("nope").exists());
    }
}
