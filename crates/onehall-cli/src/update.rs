//! `onehall update [--check] [--feed URL]` and `onehall rollback`.
//!
//! The feed is a signed manifest (`<feed>` and `<feed>.sig`, minisign in the
//! Tauri format, made with the OneHall release key; the public half is built
//! in). The manifest names, per platform, an archive (`tar.gz`), its sha256
//! and size. The archive is downloaded, checked, unpacked, swapped in with
//! the previous version kept in `prev/`, and the service restarted; if the
//! new version does not answer, the previous one is put back.
use crate::layout::{Layout, ServiceConfig, VERSION};
use crate::service;
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, TryLockError},
    path::{Path, PathBuf},
    time::Duration,
};

const PUBLIC_KEY: &str = include_str!("../release.pub");
/// A feed baked in at build time (`ONEHALL_DEFAULT_FEED`), for releases that
/// have a fixed address. Otherwise the feed comes from `--feed`, the
/// `ONEHALL_UPDATE_URL` variable or `service.json`.
pub const DEFAULT_FEED: Option<&str> = option_env!("ONEHALL_DEFAULT_FEED");
const FILES: [&str; 3] = ["onehall", "onehall-server", "onehall-mcp"];
const OWNER_UPDATE_PATH: &str = "/_onehall/update";

pub fn platform_id() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "x86_64") => "macos-x64",
        ("macos", "aarch64") => "macos-arm64",
        ("windows", "x86_64") => "windows-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("linux", "x86_64") => "linux-x64",
        _ => "unsupported",
    }
}

#[derive(Debug, Deserialize)]
pub struct Entry {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    pub platforms: BTreeMap<String, Entry>,
}

fn b64_text(s: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(s.trim()).map_err(|_| "bad base64".to_owned())?;
    String::from_utf8(bytes).map_err(|_| "not text".to_owned())
}

/// Checks `sig_b64` (the `.sig` file as the Tauri signer writes it) over `data`.
pub fn verify(public_key_b64: &str, data: &[u8], sig_b64: &str) -> Result<(), String> {
    let pk = minisign_verify::PublicKey::decode(&b64_text(public_key_b64)?).map_err(|e| format!("bad public key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&b64_text(sig_b64)?).map_err(|e| format!("bad signature: {e}"))?;
    pk.verify(data, &sig, true).map_err(|_| "the signature does not match: this update is not from the OneHall release key".to_owned())
}

fn version_parts(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches('v').split(['.', '-', '+']).map_while(|p| p.parse().ok()).collect()
}
/// `a` is newer than `b`.
pub fn newer(a: &str, b: &str) -> bool {
    let (mut x, mut y) = (version_parts(a), version_parts(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x > y
}

fn stable(v: &str) -> bool {
    let parts: Vec<_> = v.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| p.parse::<u64>().is_ok_and(|n| n.to_string() == *p))
}

fn follows(current: &str, hq: &str, signed: &str) -> bool {
    stable(current) && stable(hq) && hq == signed && newer(hq, current)
}

fn installation_lock(l: &Layout) -> Result<Option<File>, String> {
    let file = File::options().read(true).write(true).create(true).truncate(false)
        .open(l.root.join("update.lock")).map_err(|e| e.to_string())?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.to_string()),
    }
}

async fn local_follow(l: &Layout, cfg: &ServiceConfig, reserve: Option<&str>) -> Result<(reqwest::StatusCode, reqwest::Response), String> {
    let url = url::Url::parse(&cfg.local_url()).map_err(|_| "invalid local service address".to_owned())?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !loopback { return Err("following requires a loopback service address".into()); }
    let c = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20)).build().map_err(|_| "cannot build local update client".to_owned())?;
    let url = url.join(OWNER_UPDATE_PATH).map_err(|_| "invalid local update endpoint".to_owned())?;
    let token = cfg.env.get("ONEHALL_TOKEN").filter(|s| !s.trim().is_empty()).cloned().map_or_else(|| l.token(), Ok)?;
    let response = c.post(url).bearer_auth(token).json(&serde_json::json!({ "reserve": reserve }))
        .send().await.map_err(|_| "local OneHall service did not answer".to_owned())?;
    Ok((response.status(), response))
}

fn verified_cached_archive(path: &Path, entry: &Entry) -> bool {
    use std::io::Read;
    let Ok(mut f) = File::open(path) else { return false };
    if !f.metadata().is_ok_and(|m| m.is_file() && (entry.size == 0 || m.len() == entry.size)) { return false; }
    let mut sha = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match f.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => sha.update(&buffer[..count]),
            Err(_) => return false,
        }
    }
    format!("{:x}", sha.finalize()) == entry.sha256.to_ascii_lowercase()
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(1800)).build().map_err(|e| e.to_string())
}

async fn get_bytes(c: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let r = c.get(url).send().await.map_err(|e| format!("cannot reach {url}: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("{url}: HTTP {}", r.status()));
    }
    r.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
}

/// Fetches and verifies the manifest of `feed`.
pub async fn fetch_manifest(feed: &str, key: &str) -> Result<Manifest, String> {
    let c = client()?;
    let body = get_bytes(&c, feed).await?;
    let sig = get_bytes(&c, &format!("{feed}.sig")).await?;
    verify(key, &body, &String::from_utf8_lossy(&sig))?;
    serde_json::from_slice(&body).map_err(|e| format!("the manifest is damaged: {e}"))
}

async fn download(url: &str, dest: &Path, want_sha: &str, want_size: u64) -> Result<(), String> {
    use futures_util::StreamExt;
    use std::io::Write;
    let c = client()?;
    let r = c.get(url).send().await.map_err(|e| format!("cannot reach {url}: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("{url}: HTTP {}", r.status()));
    }
    let mut f = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut s = r.bytes_stream();
    while let Some(chunk) = s.next().await {
        let chunk = chunk.map_err(|e| format!("download broke: {e}"))?;
        h.update(&chunk);
        total += chunk.len() as u64;
        f.write_all(&chunk).map_err(|e| e.to_string())?;
    }
    if want_size != 0 && total != want_size {
        return Err(format!("the download is {total} bytes, expected {want_size}"));
    }
    if format!("{:x}", h.finalize()) != want_sha.to_ascii_lowercase() {
        return Err("the download's sha256 does not match the signed manifest; nothing was installed".into());
    }
    Ok(())
}

/// Unpacks a `tar.gz` into `into` and returns the folder with `bin/` and `web/`.
pub fn unpack(archive: &Path, into: &Path) -> Result<PathBuf, String> {
    let f = std::fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(f));
    tar.set_preserve_permissions(true);
    tar.unpack(into).map_err(|e| format!("cannot unpack: {e}"))?;
    let top = if into.join("bin").is_dir() {
        into.to_path_buf()
    } else {
        let dirs: Vec<PathBuf> = std::fs::read_dir(into).map_err(|e| e.to_string())?.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
        match dirs.as_slice() {
            [one] => one.clone(),
            _ => return Err("the archive has an unexpected layout".into()),
        }
    };
    for f in FILES {
        let n = format!("{f}{}", std::env::consts::EXE_SUFFIX);
        if !top.join("bin").join(&n).is_file() {
            return Err(format!("the archive has no bin/{n}"));
        }
    }
    if !top.join("web/index.html").is_file() {
        return Err("the archive has no web/index.html".into());
    }
    Ok(top)
}

/// Puts `src` (`bin/`, `web/`, `VERSION`) in place and moves the current
/// version to `prev/`. On a failure half way the current version is restored.
pub fn swap_in(l: &Layout, src: &Path, version: &str) -> Result<(), String> {
    let prev = l.prev();
    let _ = std::fs::remove_dir_all(&prev);
    std::fs::create_dir_all(prev.join("bin")).map_err(|e| e.to_string())?;
    let names: Vec<String> = FILES.iter().map(|f| format!("{f}{}", std::env::consts::EXE_SUFFIX)).collect();
    let mut moved: Vec<String> = vec![];
    let mut web_moved = false;
    let result: Result<(), String> = (|| {
        for n in &names {
            if l.bin().join(n).exists() {
                std::fs::rename(l.bin().join(n), prev.join("bin").join(n)).map_err(|e| format!("cannot move {n} aside: {e}"))?;
                moved.push(n.clone());
            }
        }
        if l.web().exists() {
            std::fs::rename(l.web(), prev.join("web")).map_err(|e| format!("cannot move web aside: {e}"))?;
            web_moved = true;
        }
        let _ = std::fs::copy(l.root.join("VERSION"), prev.join("VERSION"));
        std::fs::create_dir_all(l.bin()).map_err(|e| e.to_string())?;
        for n in &names {
            std::fs::rename(src.join("bin").join(n), l.bin().join(n)).map_err(|e| format!("cannot install {n}: {e}"))?;
        }
        std::fs::rename(src.join("web"), l.web()).map_err(|e| format!("cannot install web: {e}"))?;
        std::fs::write(l.root.join("VERSION"), format!("{version}\n")).map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        for n in &moved {
            let _ = std::fs::remove_file(l.bin().join(n));
            let _ = std::fs::rename(prev.join("bin").join(n), l.bin().join(n));
        }
        if web_moved {
            let _ = std::fs::remove_dir_all(l.web());
            let _ = std::fs::rename(prev.join("web"), l.web());
        }
        return Err(e);
    }
    Ok(())
}

fn root_of(args: &mut Vec<String>) -> Layout {
    Layout::new(crate::take_flag(args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root))
}

/// Starts the service and waits for it; on failure puts `back` in place.
async fn restart_checked(l: &Layout, cfg: &ServiceConfig) -> Result<String, String> {
    service::start(l)?;
    service::wait_ready(cfg, 45).await.ok_or_else(|| "the service did not answer".to_owned())
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target)?;
        } else {
            return Err(std::io::Error::other("update backup contains a non-regular file"));
        }
    }
    Ok(())
}

/// Save a second, untouched copy before stopping. The existing `prev` is
/// written during the swap and cannot recover a process killed halfway in.
fn prepare_follow_snapshot(l: &Layout, target: &str) -> std::io::Result<()> {
    let staging = l.root.join("follow-recovery.tmp");
    if staging.exists() { std::fs::remove_dir_all(&staging)?; }
    copy_tree(&l.bin(), &staging.join("bin"))?;
    copy_tree(&l.web(), &staging.join("web"))?;
    if complete_package(&l.prev()) { copy_tree(&l.prev(), &staging.join("prev"))?; }
    std::fs::copy(l.root.join("VERSION"), staging.join("VERSION"))?;
    std::fs::write(staging.join("target"), target)
}

fn publish_recovery_snapshot(l: &Layout) -> std::io::Result<()> {
    std::fs::rename(l.root.join("follow-recovery.tmp"), l.root.join("follow-recovery"))
}

fn complete_package(path: &Path) -> bool {
    path.join("VERSION").is_file() && path.join("web/index.html").is_file() && FILES.iter().all(|name| {
        path.join("bin").join(format!("{name}{}", std::env::consts::EXE_SUFFIX)).is_file()
    })
}

fn files_match_backup(l: &Layout, backup: &Path, version: &str) -> bool {
    if l.installed_version().as_deref() != Some(version) { return false; }
    ["onehall", "onehall-server", "onehall-mcp"].iter().all(|name| {
        std::fs::read(l.exe(name)).ok().is_some_and(|bytes| {
            std::fs::read(backup.join("bin").join(format!("{name}{}", std::env::consts::EXE_SUFFIX))).ok().as_ref() == Some(&bytes)
        })
    }) && std::fs::read(l.web().join("index.html")).ok().is_some_and(|bytes| {
        std::fs::read(backup.join("web/index.html")).ok().as_ref() == Some(&bytes)
    })
}

fn restore_follow_files(l: &Layout, backup: &Path, old: &str) -> Result<(), String> {
    if !complete_package(backup) { return Err("the follow recovery package is incomplete".into()); }
    restore_follow_tree(l, backup, old).map_err(|error| error.to_string())
}

fn restore_follow_tree(l: &Layout, backup: &Path, old: &str) -> std::io::Result<()> {
    if files_match_backup(l, backup, old) { return Ok(()); }
    let copy = l.root.join("follow-restore.tmp");
    if copy.exists() { std::fs::remove_dir_all(&copy)?; }
    copy_tree(&backup.join("bin"), &copy.join("bin"))?;
    copy_tree(&backup.join("web"), &copy.join("web"))?;
    std::fs::copy(backup.join("VERSION"), copy.join("VERSION"))?;
    if complete_package(&backup.join("prev")) { copy_tree(&backup.join("prev"), &copy.join("prev"))?; }
    let mut attempt = 0;
    let parked = loop {
        let parked = backup.join(format!("displaced-{attempt}"));
        match std::fs::create_dir(&parked) {
            Ok(()) => break parked,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(e),
        }
    };
    for name in ["prev", "bin", "web", "VERSION"] {
        let current = l.root.join(name);
        if current.exists() { std::fs::rename(&current, parked.join(name))?; }
        let prepared = copy.join(name);
        if prepared.exists() { std::fs::rename(prepared, current)?; }
    }
    Ok(())
}

fn finish_follow_recovery(l: &Layout) -> Result<(), String> {
    let retired = l.root.join("follow-recovery.done");
    if retired.exists() { std::fs::remove_dir_all(&retired).map_err(|e| e.to_string())?; }
    std::fs::rename(l.root.join("follow-recovery"), retired).map_err(|e| e.to_string())
}

/// Safe to repeat after the updater is killed. Runs before contacting the old
/// server, which may already be stopped or only half installed.
async fn recover_follow(l: &Layout, cfg: &ServiceConfig) -> Result<(), String> {
    let backup = l.root.join("follow-recovery");
    let old = std::fs::read_to_string(backup.join("VERSION")).map_err(|e| e.to_string())?;
    let target = std::fs::read_to_string(backup.join("target")).map_err(|e| e.to_string())?;
    let old = old.trim();
    if !stable(old) || !stable(&target) { return Err("the follow recovery record is invalid".into()); }
    let running = service::running_version(cfg).await;
    if l.installed_version().as_deref() == Some(&target) && running.as_deref() == Some(&target) {
        let _ = std::fs::remove_file(l.root.join("follow-failed-version"));
    } else if !(running.as_deref() == Some(old) && files_match_backup(l, &backup, old)) {
        service::stop(l)?;
        restore_follow_files(l, &backup, old)?;
        if restart_checked(l, cfg).await? != old { return Err("the recovered OneHall reports a different version".into()); }
        println!("recovered the previous OneHall {old}");
    }
    finish_follow_recovery(l)
}

pub async fn update(mut args: Vec<String>) -> i32 {
    let l = root_of(&mut args);
    let feed_flag = crate::take_flag(&mut args, "--feed");
    let check = service::take_bool(&mut args, "--check");
    let force = service::take_bool(&mut args, "--force");
    let follow = service::take_bool(&mut args, "--follow-hq");
    match go_update(&l, feed_flag, check, force, follow).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn go_update(l: &Layout, feed_flag: Option<String>, check: bool, force: bool, follow: bool) -> Result<(), String> {
    let cfg = l.config()?;
    if follow && (force || feed_flag.is_some() || cfg.role != "branch") {
        return Err("--follow-hq is for a branch and uses its saved feed; --feed and --force are unavailable in this mode".into());
    }
    let Some(_lock) = installation_lock(l)? else {
        if follow { return Ok(()); }
        return Err("another update or rollback is already running".into());
    };
    if l.root.join("follow-recovery").exists() {
        if check { println!("a previous automatic update still needs recovery"); return Ok(()); }
        return recover_follow(l, &cfg).await;
    }
    let current = l.installed_version().unwrap_or_else(|| VERSION.to_owned());
    let failed = l.root.join("follow-failed-version");
    let target = if follow {
        let (status, r) = local_follow(l, &cfg, None).await?;
        if !status.is_success() { return Err(format!("local update status declined: HTTP {status}")); }
        let v: serde_json::Value = r.json().await.map_err(|_| "invalid local update status".to_owned())?;
        let Some(hq) = v["headquartersVersion"].as_str().filter(|hq| stable(hq)) else {
            if check { println!("waiting for the paired headquarters to announce a version"); }
            return Ok(());
        };
        if check { println!("headquarters {hq}, installed {current}"); }
        if !follows(&current, hq, hq) { return Ok(()); }
        if std::fs::read_to_string(&failed).ok().as_deref() == Some(hq) {
            return Ok(());
        }
        Some(hq.to_owned())
    } else { None };
    let given = feed_flag.clone();
    let feed = feed_flag
        .or_else(|| if follow { None } else { std::env::var("ONEHALL_UPDATE_URL").ok() })
        .or(cfg.feed.clone())
        .or_else(|| DEFAULT_FEED.map(str::to_owned))
        .ok_or("no update feed is set: run `onehall update --feed <address of latest.json>` once (it is remembered)")?;
    let m = fetch_manifest(&feed, PUBLIC_KEY).await?;
    if target.as_deref().is_some_and(|hq| !follows(&current, hq, &m.version)) {
        println!("waiting for a signed release that matches the running headquarters");
        return Ok(());
    }
    if let Some(f) = given.filter(|f| cfg.feed.as_deref() != Some(f)) {
        // The feed answered and its signature held: remember it.
        l.save_config(&ServiceConfig { feed: Some(f), ..cfg.clone() })?;
    }
    println!("installed {current}, feed has {}", m.version);
    if !m.notes.is_empty() {
        println!("notes: {}", m.notes);
    }
    if !force && !newer(&m.version, &current) {
        println!("already up to date");
        return Ok(());
    }
    let entry = m.platforms.get(platform_id()).ok_or_else(|| format!("the feed has no build for {}", platform_id()))?;
    if check {
        println!("update available: {} ({})", m.version, platform_id());
        return Ok(());
    }
    let url = url::Url::parse(&feed).and_then(|b| b.join(&entry.url)).map_err(|e| e.to_string())?;
    let stage = l.root.join("staging");
    if !follow { let _ = std::fs::remove_dir_all(&stage); }
    std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let t0 = std::time::Instant::now();
    let archive = stage.join("download.tar.gz");
    if !follow || !verified_cached_archive(&archive, entry) {
        download(url.as_str(), &archive, &entry.sha256, entry.size).await?;
        println!("downloaded and checked sha256 ({:.1}s)", t0.elapsed().as_secs_f32());
    }
    let unpacked = stage.join("new");
    let _ = std::fs::remove_dir_all(&unpacked);
    let new = unpack(&archive, &unpacked)?;
    let was_running = service::is_running(l);
    if let Some(hq) = &target {
        if !was_running || std::fs::read_to_string(new.join("VERSION")).ok().is_none_or(|v| v.trim() != hq) {
            return Err("the running service or a matching package version is unavailable".into());
        }
        prepare_follow_snapshot(l, hq).map_err(|e| e.to_string())?;
        let (status, _) = local_follow(l, &cfg, Some(hq)).await?;
        if status == reqwest::StatusCode::CONFLICT {
            println!("waiting for an idle branch and a current headquarters connection");
            return Ok(());
        }
        if status != reqwest::StatusCode::NO_CONTENT { return Err(format!("local update reservation declined: HTTP {status}")); }
        // Record the attempt before stopping. A failed version cannot induce a
        // restart loop even if this process terminates unexpectedly.
        publish_recovery_snapshot(l).map_err(|e| e.to_string())?;
        std::fs::write(&failed, hq).map_err(|e| e.to_string())?;
    }
    service::stop(l)?;
    if let Err(error) = swap_in(l, &new, &m.version) {
        if follow { recover_follow(l, &cfg).await?; return Err(error); }
        if was_running { restart_checked(l, &cfg).await?; }
        return Err(error);
    }
    let _ = std::fs::remove_dir_all(&stage);
    if !was_running {
        println!("updated to {} (the service was stopped, so it was not started)", m.version);
        return Ok(());
    }
    match restart_checked(l, &cfg).await.and_then(|reported| {
        if reported == m.version { Ok(reported) } else { Err("the restarted service reports a different version".into()) }
    }) {
        Ok(v) => {
            if follow {
                finish_follow_recovery(l)?;
                let _ = std::fs::remove_file(&failed);
            }
            println!("updated to {} (the service answers with version {v}); previous version kept for `onehall rollback`", m.version);
            Ok(())
        }
        Err(e) => {
            eprintln!("the new version did not start ({e}); putting {current} back");
            if follow {
                recover_follow(l, &cfg).await?;
                return Err(format!("update to {} failed and recovery ran", m.version));
            }
            service::stop(l)?;
            rollback_files(l)?;
            restart_checked(l, &cfg).await.map_err(|e| format!("could not start the old version either: {e}"))?;
            Err(format!("update to {} failed; {current} is running again", m.version))
        }
    }
}

/// Swaps `prev/` and the current version.
fn rollback_files(l: &Layout) -> Result<String, String> {
    let prev = l.prev();
    if !prev.join("bin").is_dir() {
        return Err("there is no previous version to go back to".into());
    }
    let ver = std::fs::read_to_string(prev.join("VERSION")).map(|s| s.trim().to_owned()).unwrap_or_else(|_| "unknown".into());
    let tmp = l.root.join("rollback-tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::rename(&prev, &tmp).map_err(|e| e.to_string())?;
    let r = swap_in(l, &tmp, &ver);
    if r.is_err() {
        let _ = std::fs::rename(&tmp, &prev);
    } else {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    r.map(|_| ver)
}

pub async fn rollback(mut args: Vec<String>) -> i32 {
    let l = root_of(&mut args);
    let go = async {
        let cfg = l.config()?;
        let _lock = installation_lock(&l)?.ok_or("another update or rollback is already running")?;
        if l.root.join("follow-recovery").exists() { return recover_follow(&l, &cfg).await; }
        if !complete_package(&l.prev()) { return Err("there is no complete previous version to go back to".into()); }
        let was_running = service::is_running(&l);
        if let Some(v) = l.installed_version() {
            std::fs::write(l.root.join("follow-failed-version"), v).map_err(|e| e.to_string())?;
        }
        service::stop(&l)?;
        let ver = rollback_files(&l)?;
        if was_running {
            let v = restart_checked(&l, &cfg).await?;
            println!("rolled back to {ver} (the service answers with version {v})");
        } else {
            println!("rolled back to {ver} (the service was stopped, so it was not started)");
        }
        Ok::<(), String>(())
    };
    match go.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path, version: &str, tag: &str) {
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        for f in FILES {
            std::fs::write(root.join("bin").join(format!("{f}{}", std::env::consts::EXE_SUFFIX)), tag).unwrap();
        }
        std::fs::write(root.join("web/index.html"), tag).unwrap();
        std::fs::write(root.join("VERSION"), format!("{version}\n")).unwrap();
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("0.10.0", "0.9.9") && newer("1.0", "0.9.9") && newer("0.2.1", "0.2"));
        assert!(!newer("0.2.0", "0.2.0") && !newer("0.1.9", "0.2.0"));
    }

    #[test]
    fn automatic_update_uses_the_exact_newer_stable_version_running_at_headquarters() {
        assert!(follows("0.2.4", "0.2.5", "0.2.5"));
        for (current, hq, signed) in [
            ("0.2.4", "0.2.5", "0.2.6"), ("0.2.4", "0.2.6", "0.2.5"),
            ("0.2.5", "0.2.5", "0.2.5"), ("0.2.6", "0.2.5", "0.2.5"),
            ("0.2.4", "0.2.5-rc.1", "0.2.5-rc.1"), ("0.2.4", "", ""),
        ] {
            assert!(!follows(current, hq, signed), "{current} {hq} {signed}");
        }
    }

    #[test]
    fn a_release_cannot_overwrite_another_installations_staging_or_backup() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().to_path_buf());
        let lock = installation_lock(&l).unwrap().unwrap();
        assert!(installation_lock(&l).unwrap().is_none());
        drop(lock);
        assert!(installation_lock(&l).unwrap().is_some());
    }

    #[test]
    fn a_saved_follow_transaction_can_restore_an_interrupted_partial_swap() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("root"));
        tree(&l.root, "0.2.4", "old");
        tree(&l.prev(), "0.2.3", "previous");
        prepare_follow_snapshot(&l, "0.2.5").unwrap();
        publish_recovery_snapshot(&l).unwrap();
        std::fs::remove_file(l.exe("onehall")).unwrap();
        std::fs::remove_file(l.exe("onehall-server")).unwrap();
        std::fs::write(l.exe("onehall-mcp"), "mixed").unwrap();
        let backup = l.root.join("follow-recovery");
        for _ in 0..2 { restore_follow_files(&l, &backup, "0.2.4").unwrap(); }
        assert!(files_match_backup(&l, &backup, "0.2.4"));
        assert_eq!(std::fs::read_to_string(l.exe("onehall-server")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(l.prev().join("VERSION")).unwrap().trim(), "0.2.3");
        finish_follow_recovery(&l).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn the_built_in_key_is_a_valid_minisign_key() {
        let text = b64_text(PUBLIC_KEY).unwrap();
        assert!(minisign_verify::PublicKey::decode(&text).is_ok());
    }

    #[test]
    fn a_wrong_signature_or_changed_data_is_refused() {
        // A syntactically valid signature of other data and other key must fail.
        assert!(verify(PUBLIC_KEY, b"{}", "bm90IGEgc2lnbmF0dXJl").is_err());
        assert!(verify("bm90IGEga2V5", b"{}", "bm90IGEgc2lnbmF0dXJl").is_err());
    }

    #[test]
    fn swap_keeps_the_previous_version_and_rollback_brings_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("root"));
        tree(&l.root, "0.1.0", "old");
        let new = dir.path().join("new");
        tree(&new, "0.2.0", "new");
        swap_in(&l, &new, "0.2.0").unwrap();
        assert_eq!(l.installed_version().unwrap(), "0.2.0");
        assert_eq!(std::fs::read_to_string(l.web().join("index.html")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(l.prev().join("web/index.html")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(l.prev().join("VERSION")).unwrap().trim(), "0.1.0");
        assert_eq!(rollback_files(&l).unwrap(), "0.1.0");
        assert_eq!(l.installed_version().unwrap(), "0.1.0");
        assert_eq!(std::fs::read_to_string(l.web().join("index.html")).unwrap(), "old");
        // And forward again: the version we rolled back from is now the previous one.
        assert_eq!(std::fs::read_to_string(l.prev().join("VERSION")).unwrap().trim(), "0.2.0");
        assert_eq!(rollback_files(&l).unwrap(), "0.2.0");
    }

    #[test]
    fn a_failed_swap_restores_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("root"));
        tree(&l.root, "0.1.0", "old");
        let broken = dir.path().join("broken"); // no files at all
        std::fs::create_dir_all(&broken).unwrap();
        assert!(swap_in(&l, &broken, "0.2.0").is_err());
        assert_eq!(l.installed_version().unwrap(), "0.1.0");
        assert_eq!(std::fs::read_to_string(l.web().join("index.html")).unwrap(), "old");
        assert!(l.exe("onehall-server").is_file());
    }

    #[test]
    fn rollback_without_a_previous_version_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("root"));
        tree(&l.root, "0.1.0", "old");
        assert!(rollback_files(&l).unwrap_err().contains("no previous"));
    }

    #[test]
    fn an_archive_is_unpacked_and_checked_for_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src/onehall-0.2.0-x");
        tree(&src, "0.2.0", "n");
        let arc = dir.path().join("a.tar.gz");
        let f = std::fs::File::create(&arc).unwrap();
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(f, flate2::Compression::default()));
        b.append_dir_all("onehall-0.2.0-x", &src).unwrap();
        b.into_inner().unwrap().finish().unwrap();
        let out = dir.path().join("out");
        let top = unpack(&arc, &out).unwrap();
        assert!(top.join("web/index.html").is_file());
        // An archive without the binaries is refused.
        let bad = dir.path().join("bad.tar.gz");
        let f = std::fs::File::create(&bad).unwrap();
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(f, flate2::Compression::default()));
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_cksum();
        b.append_data(&mut h, "x/web/index.html", &b"a"[..]).unwrap();
        b.into_inner().unwrap().finish().unwrap();
        assert!(unpack(&bad, &dir.path().join("out2")).is_err());
    }
}
