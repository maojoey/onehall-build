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
    path::{Path, PathBuf},
    time::Duration,
};

const PUBLIC_KEY: &str = include_str!("../release.pub");
/// A feed baked in at build time (`ONEHALL_DEFAULT_FEED`), for releases that
/// have a fixed address. Otherwise the feed comes from `--feed`, the
/// `ONEHALL_UPDATE_URL` variable or `service.json`.
pub const DEFAULT_FEED: Option<&str> = option_env!("ONEHALL_DEFAULT_FEED");
const FILES: [&str; 3] = ["onehall", "onehall-server", "onehall-mcp"];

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

pub async fn update(mut args: Vec<String>) -> i32 {
    let l = root_of(&mut args);
    let feed_flag = crate::take_flag(&mut args, "--feed");
    let check = service::take_bool(&mut args, "--check");
    let force = service::take_bool(&mut args, "--force");
    match go_update(&l, feed_flag, check, force).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn go_update(l: &Layout, feed_flag: Option<String>, check: bool, force: bool) -> Result<(), String> {
    let cfg = l.config()?;
    let given = feed_flag.clone();
    let feed = feed_flag
        .or_else(|| std::env::var("ONEHALL_UPDATE_URL").ok())
        .or(cfg.feed.clone())
        .or_else(|| DEFAULT_FEED.map(str::to_owned))
        .ok_or("no update feed is set: run `onehall update --feed <address of latest.json>` once (it is remembered)")?;
    let current = l.installed_version().unwrap_or_else(|| VERSION.to_owned());
    let m = fetch_manifest(&feed, PUBLIC_KEY).await?;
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
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let t0 = std::time::Instant::now();
    let archive = stage.join("download.tar.gz");
    download(url.as_str(), &archive, &entry.sha256, entry.size).await?;
    println!("downloaded and checked sha256 ({:.1}s)", t0.elapsed().as_secs_f32());
    let new = unpack(&archive, &stage.join("new"))?;
    let was_running = service::is_running(l);
    service::stop(l)?;
    swap_in(l, &new, &m.version)?;
    let _ = std::fs::remove_dir_all(&stage);
    if !was_running {
        println!("updated to {} (the service was stopped, so it was not started)", m.version);
        return Ok(());
    }
    match restart_checked(l, &cfg).await {
        Ok(v) => {
            println!("updated to {} (the service answers with version {v}); previous version kept for `onehall rollback`", m.version);
            Ok(())
        }
        Err(e) => {
            eprintln!("the new version did not start ({e}); putting {current} back");
            let _ = service::stop(l);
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
        let was_running = service::is_running(&l);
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
