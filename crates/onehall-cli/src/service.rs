//! `onehall service install|uninstall|start|stop|restart|status|run`.
//!
//! Mac: a LaunchAgent that starts at login. Windows: a scheduled task at
//! logon that runs only while the user is logged on, with the normal token
//! (no elevation). Linux: a systemd user unit (see `loginctl enable-linger`
//! for running without a login). All three run `onehall service run`, which
//! reads `service.json`, sets the environment, writes the log and starts
//! `onehall-server`.
use crate::layout::{non_empty_dir, service_path, Layout, ServiceConfig, VERSION};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const MAC_LABEL: &str = "com.onehall.hall";
pub const LINUX_UNIT: &str = "onehall-hall.service";
pub const WIN_TASK: &str = "OneHall";
const FILES: [&str; 3] = ["onehall", "onehall-server", "onehall-mcp"];

// ------------------------------------------------------------ generators

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent plist.
pub fn mac_plist(l: &Layout) -> String {
    let log = l.logs().join("launchd.log");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n  <key>Label</key><string>{MAC_LABEL}</string>\n  <key>ProgramArguments</key><array><string>{}</string><string>service</string><string>run</string><string>--root</string><string>{}</string></array>\n  <key>WorkingDirectory</key><string>{}</string>\n  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n  <key>ThrottleInterval</key><integer>5</integer>\n  <key>ProcessType</key><string>Interactive</string>\n  <key>StandardOutPath</key><string>{}</string>\n  <key>StandardErrorPath</key><string>{}</string>\n</dict></plist>\n",
        xml(&l.exe("onehall").to_string_lossy()),
        xml(&l.root.to_string_lossy()),
        xml(&l.root.to_string_lossy()),
        xml(&log.to_string_lossy()),
        xml(&log.to_string_lossy()),
    )
}

fn systemd_quote(p: &Path) -> String {
    format!("\"{}\"", p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
}

/// The systemd user unit.
pub fn systemd_unit(l: &Layout) -> String {
    format!(
        "[Unit]\nDescription=OneHall hall ({})\nAfter=network-online.target\nStartLimitIntervalSec=0\n\n[Service]\nType=simple\nWorkingDirectory={}\nExecStart={} service run --root {}\nRestart=on-failure\nRestartSec=5\nDelegate=yes\n\n[Install]\nWantedBy=default.target\n",
        l.root.display(),
        // WorkingDirectory takes the raw path: older systemd rejects quotes there.
        l.root.to_string_lossy().replace('%', "%%"),
        systemd_quote(&l.exe("onehall")),
        systemd_quote(&l.root),
    )
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// PowerShell that registers the logon task (normal token, only when logged on).
pub fn windows_register_script(l: &Layout) -> String {
    let exe = l.exe("onehall").to_string_lossy().into_owned();
    let args = format!("--headless \"{exe}\" service run --root \"{}\"", l.root.display());
    format!(
        "$ErrorActionPreference='Stop'\n$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name\n$a = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument {}\n$t = New-ScheduledTaskTrigger -AtLogOn -User $me\n$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -RestartCount 99 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew\n$p = New-ScheduledTaskPrincipal -UserId $me -LogonType Interactive -RunLevel Limited\nRegister-ScheduledTask -TaskName {WIN_TASK} -Action $a -Trigger $t -Settings $s -Principal $p -Force | Out-Null\n",
        ps_quote(&args)
    )
}

// --------------------------------------------------------------- helpers

fn run_ok(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("cannot run {:?}: {e}", cmd.get_program()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{:?} failed: {}{}", cmd.get_program(), String::from_utf8_lossy(&out.stderr).trim(), String::from_utf8_lossy(&out.stdout).trim()))
    }
}

fn powershell(script: &str) -> Result<String, String> {
    use base64::Engine as _;
    let utf16: Vec<u8> = format!("$ProgressPreference='SilentlyContinue'\n{script}").encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let enc = base64::engine::general_purpose::STANDARD.encode(utf16);
    run_ok(Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &enc]))
}

fn uid() -> String {
    run_ok(Command::new("id").arg("-u")).unwrap_or_default().trim().to_owned()
}
fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_default()
}
fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{MAC_LABEL}.plist"))
}
fn unit_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| home().join(".config")).join("systemd/user").join(LINUX_UNIT)
}

// ---------------------------------------------------------------- control

pub fn start(l: &Layout) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let target = format!("gui/{}", uid());
        if status_raw(l).0 {
            return Ok(());
        }
        let boot = run_ok(Command::new("launchctl").args(["bootstrap", &target]).arg(plist_path()));
        if boot.is_err() {
            // Already loaded but not running: kick it.
            run_ok(Command::new("launchctl").args(["kickstart", "-k", &format!("{target}/{MAC_LABEL}")]))?;
        }
        Ok(())
    } else if cfg!(windows) {
        powershell(&format!("Start-ScheduledTask -TaskName {WIN_TASK}")).map(|_| ())
    } else {
        run_ok(Command::new("systemctl").args(["--user", "start", LINUX_UNIT])).map(|_| ())
    }
}

pub fn stop(l: &Layout) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let _ = run_ok(Command::new("launchctl").args(["bootout", &format!("gui/{}/{MAC_LABEL}", uid())]));
    } else if cfg!(windows) {
        powershell(&format!("Stop-ScheduledTask -TaskName {WIN_TASK} -ErrorAction SilentlyContinue"))?;
    } else {
        run_ok(Command::new("systemctl").args(["--user", "stop", LINUX_UNIT]))?;
    }
    // Wait until the port is free, so the next start can bind.
    if let Ok(cfg) = l.config() {
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            if !port_busy(&cfg) && !status_raw(l).0 { return Ok(()); }
            std::thread::sleep(Duration::from_millis(300));
        }
        if port_busy(&cfg) || status_raw(l).0 {
            return Err("the OneHall service did not stop; package files were not changed".into());
        }
    }
    Ok(())
}

/// (running, detail)
fn status_raw(_l: &Layout) -> (bool, String) {
    if cfg!(target_os = "macos") {
        match run_ok(Command::new("launchctl").args(["print", &format!("gui/{}/{MAC_LABEL}", uid())])) {
            Ok(t) => {
                let running = t.contains("state = running");
                let pid = t.lines().find(|l| l.trim_start().starts_with("pid = ")).map(|l| l.trim().to_owned()).unwrap_or_default();
                (running, format!("LaunchAgent {MAC_LABEL} loaded {pid}"))
            }
            Err(_) => (false, "LaunchAgent not loaded".into()),
        }
    } else if cfg!(windows) {
        match powershell(&format!("(Get-ScheduledTask -TaskName {WIN_TASK} -ErrorAction Stop).State")) {
            Ok(t) => (t.trim() == "Running", format!("scheduled task {WIN_TASK}: {}", t.trim())),
            Err(_) => (false, "scheduled task not registered".into()),
        }
    } else {
        let t = run_ok(Command::new("systemctl").args(["--user", "is-active", LINUX_UNIT])).unwrap_or_else(|_| "inactive".into());
        (t.trim() == "active", format!("systemd user unit {LINUX_UNIT}: {}", t.trim()))
    }
}

pub fn is_running(l: &Layout) -> bool {
    status_raw(l).0
}

fn port_busy(cfg: &ServiceConfig) -> bool {
    let target = cfg.local_url().trim_start_matches("http://").to_owned();
    use std::net::ToSocketAddrs;
    target.to_socket_addrs().ok().and_then(|mut a| a.next()).is_some_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(500)).is_ok())
}

/// The version the running server reports, once it answers.
pub async fn running_version(cfg: &ServiceConfig) -> Option<String> {
    let c = reqwest::Client::builder().timeout(Duration::from_secs(3)).build().ok()?;
    let v: serde_json::Value = c.get(format!("{}/_hall/version", cfg.local_url())).send().await.ok()?.json().await.ok()?;
    v["version"].as_str().map(str::to_owned)
}

pub async fn wait_ready(cfg: &ServiceConfig, secs: u64) -> Option<String> {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = running_version(cfg).await {
            return Some(v);
        }
        if Instant::now() >= end {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ----------------------------------------------------------------- install

struct InstallOpts {
    root: PathBuf,
    cfg: ServiceConfig,
    no_path: bool,
}

fn parse_install(args: &mut Vec<String>) -> Result<InstallOpts, String> {
    let root = crate::take_flag(args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root);
    let role = crate::take_flag(args, "--role").unwrap_or_else(|| "branch".into());
    if !["hq", "branch"].contains(&role.as_str()) {
        return Err("--role is hq or branch".into());
    }
    let host = crate::take_flag(args, "--host").unwrap_or_else(|| "127.0.0.1".into());
    let port: u16 = match crate::take_flag(args, "--port") {
        Some(p) => p.parse().map_err(|_| "--port needs a number".to_owned())?,
        None => 47700,
    };
    let default_name = if role == "hq" { "hq".to_owned() } else { default_branch_name() };
    let name = crate::take_flag(args, "--name").unwrap_or(default_name);
    let allow_any = take_bool(args, "--allow-any-host");
    let no_path = take_bool(args, "--no-path");
    let mut env = std::collections::BTreeMap::new();
    while let Some(kv) = crate::take_flag(args, "--env") {
        let (k, v) = kv.split_once('=').ok_or("--env needs KEY=VALUE")?;
        env.insert(k.to_owned(), v.to_owned());
    }
    let feed = crate::take_flag(args, "--feed");
    let codeg_url = crate::take_flag(args, "--codeg-url");
    if let Some(extra) = args.first() {
        return Err(format!("unknown argument {extra}"));
    }
    if !onehall_core::cross::store::name_valid(&name) {
        return Err("--name must be 1-40 characters without a slash".into());
    }
    let cfg = ServiceConfig {
        role,
        name,
        host,
        port,
        allow_any_host: allow_any,
        path: service_path(&std::env::var("PATH").unwrap_or_default()),
        env,
        feed,
        codeg_url,
    };
    Ok(InstallOpts { root, cfg, no_path })
}

pub fn take_bool(args: &mut Vec<String>, name: &str) -> bool {
    let n = args.len();
    args.retain(|a| a != name);
    args.len() != n
}

fn default_branch_name() -> String {
    let h = run_ok(&mut Command::new("hostname")).unwrap_or_default();
    let h: String = h.trim().split('.').next().unwrap_or("").chars().filter(|c| c.is_alphanumeric() || *c == '-').collect();
    if h.is_empty() { "branch".into() } else { h.to_lowercase() }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
}

/// Copies the binaries and the web app of the unpacked archive that this
/// executable sits in (`<archive>/bin/onehall`, `<archive>/web`).
fn lay_out(l: &Layout) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let src_bin = exe.parent().ok_or("cannot find the archive")?.to_path_buf();
    let in_place = src_bin.canonicalize().ok() == l.bin().canonicalize().ok();
    if in_place {
        return Ok(());
    }
    let src_web = src_bin.parent().map(|p| p.join("web")).filter(|p| p.join("index.html").is_file()).ok_or("the web files (web/index.html) are not next to bin/; run this from the unpacked archive")?;
    for f in FILES {
        let name = format!("{f}{}", std::env::consts::EXE_SUFFIX);
        if !src_bin.join(&name).is_file() {
            return Err(format!("{name} is not next to this program; run it from the unpacked archive"));
        }
    }
    std::fs::create_dir_all(l.bin()).map_err(|e| e.to_string())?;
    for f in FILES {
        let name = format!("{f}{}", std::env::consts::EXE_SUFFIX);
        let dest = l.bin().join(&name);
        // A reinstall over a running copy: move the old file aside first.
        if dest.exists() {
            let _ = std::fs::rename(&dest, l.bin().join(format!("{name}.old")));
        }
        std::fs::copy(src_bin.join(&name), &dest).map_err(|e| format!("copy {name}: {e}"))?;
        let _ = std::fs::remove_file(l.bin().join(format!("{name}.old")));
    }
    let _ = std::fs::remove_dir_all(l.web());
    copy_dir(&src_web, &l.web()).map_err(|e| format!("copy web: {e}"))?;
    Ok(())
}

fn private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn install_shim(l: &Layout) -> String {
    if cfg!(windows) {
        let bin = l.bin().to_string_lossy().into_owned();
        let script = format!(
            "$b = {}\n$p = [Environment]::GetEnvironmentVariable('Path','User')\nif (-not (($p -split ';') -contains $b)) {{ [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ';' + $b), 'User') }}",
            ps_quote(&bin)
        );
        return match powershell(&script) {
            Ok(_) => "added the bin folder to your user PATH (open a new terminal to use `onehall`)".into(),
            Err(e) => format!("could not add to PATH: {e}"),
        };
    }
    let dir = home().join(".local/bin");
    let link = dir.join("onehall");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        if let Ok(existing) = std::fs::read_link(&link) {
            if existing != l.exe("onehall") {
                let _ = std::fs::remove_file(&link);
            }
        }
        if !link.exists() && std::os::unix::fs::symlink(l.exe("onehall"), &link).is_err() {
            return format!("could not link {}", link.display());
        }
    }
    let on_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|p| p == dir);
    if on_path {
        format!("`onehall` is linked at {}", link.display())
    } else {
        format!("linked {}; add it to PATH: export PATH=\"$HOME/.local/bin:$PATH\"", link.display())
    }
}

fn remove_shim(l: &Layout) {
    if cfg!(windows) {
        let bin = l.bin().to_string_lossy().into_owned();
        let script = format!(
            "$b = {}\n$p = [Environment]::GetEnvironmentVariable('Path','User')\n$n = (($p -split ';') | Where-Object {{ $_ -and $_ -ne $b }}) -join ';'\n[Environment]::SetEnvironmentVariable('Path', $n, 'User')",
            ps_quote(&bin)
        );
        let _ = powershell(&script);
        return;
    }
    let link = home().join(".local/bin/onehall");
    if std::fs::read_link(&link).is_ok_and(|t| t == l.exe("onehall")) {
        let _ = std::fs::remove_file(link);
    }
}

fn install_unit(l: &Layout) -> Result<String, String> {
    if cfg!(target_os = "macos") {
        let p = plist_path();
        std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&p, mac_plist(l)).map_err(|e| e.to_string())?;
        Ok(format!("LaunchAgent {}", p.display()))
    } else if cfg!(windows) {
        powershell(&windows_register_script(l))?;
        Ok(format!("scheduled task {WIN_TASK} (at logon, only when logged on)"))
    } else {
        let p = unit_path();
        std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&p, systemd_unit(l)).map_err(|e| e.to_string())?;
        run_ok(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run_ok(Command::new("systemctl").args(["--user", "enable", LINUX_UNIT]))?;
        let user = std::env::var("USER").unwrap_or_default();
        let linger = run_ok(Command::new("loginctl").args(["show-user", &user, "-p", "Linger"])).unwrap_or_default();
        let note = if linger.contains("Linger=yes") { String::new() } else { "; to run without a login session: sudo loginctl enable-linger $USER".into() };
        Ok(format!("systemd user unit {}{note}", p.display()))
    }
}

async fn install(mut args: Vec<String>) -> Result<(), String> {
    let o = parse_install(&mut args)?;
    let l = Layout::new(o.root);
    let existing = l.config_file().is_file();
    if l.root.exists() && !existing && non_empty_dir(&l.root) {
        return Err(format!("{} already exists and is not an OneHall install; choose another --root or remove it", l.root.display()));
    }
    if !existing {
        // A new install must not sit on a port that is already taken.
        if port_busy(&o.cfg) {
            return Err(format!("port {} on {} is already in use; pick another with --port", o.cfg.port, o.cfg.host));
        }
    } else {
        let _ = stop(&l);
    }
    if o.cfg.role == "hq" && o.cfg.host == "127.0.0.1" {
        println!("note: the headquarters listens on 127.0.0.1 only; branches on other machines need --host <address> (or 0.0.0.0 with --allow-any-host)");
    }
    private_dir(&l.root).map_err(|e| e.to_string())?;
    private_dir(&l.data()).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(l.logs()).map_err(|e| e.to_string())?;
    lay_out(&l)?;
    std::fs::write(l.root.join("VERSION"), format!("{VERSION}\n")).map_err(|e| e.to_string())?;
    l.save_config(&o.cfg)?;
    let what = install_unit(&l)?;
    println!("installed: {what}");
    println!("folder: {}", l.root.display());
    if !o.no_path {
        println!("{}", install_shim(&l));
    }
    start(&l)?;
    match wait_ready(&o.cfg, 40).await {
        Some(v) => println!("running: {} (version {v})", o.cfg.local_url()),
        None => return Err(format!("the service did not answer within 40 s; see {}", l.logs().join("server.log").display())),
    }
    println!("web page login password: run `onehall token`");
    Ok(())
}

async fn uninstall(mut args: Vec<String>) -> Result<(), String> {
    let root = crate::take_flag(&mut args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root);
    let purge = take_bool(&mut args, "--purge");
    let yes = take_bool(&mut args, "--yes");
    let l = Layout::new(root);
    let _ = stop(&l);
    if cfg!(target_os = "macos") {
        let _ = std::fs::remove_file(plist_path());
    } else if cfg!(windows) {
        let _ = powershell(&format!("Unregister-ScheduledTask -TaskName {WIN_TASK} -Confirm:$false -ErrorAction SilentlyContinue"));
    } else {
        let _ = run_ok(Command::new("systemctl").args(["--user", "disable", LINUX_UNIT]));
        let _ = std::fs::remove_file(unit_path());
        let _ = run_ok(Command::new("systemctl").args(["--user", "daemon-reload"]));
    }
    remove_shim(&l);
    println!("service removed");
    if !purge {
        println!("files and data are kept in {}; add --purge --yes to delete them", l.root.display());
        return Ok(());
    }
    if !yes {
        return Err("--purge deletes the database and all files; add --yes to confirm".into());
    }
    if !l.config_file().is_file() || l.root.components().count() < 3 {
        return Err(format!("{} does not look like an OneHall folder; not deleting", l.root.display()));
    }
    if cfg!(windows) {
        // This program sits in the folder: delete it after we exit.
        let script = format!("Start-Sleep -Seconds 3; Remove-Item -LiteralPath {} -Recurse -Force", ps_quote(&l.root.to_string_lossy()));
        use base64::Engine as _;
        let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let enc = base64::engine::general_purpose::STANDARD.encode(utf16);
        Command::new("powershell.exe").args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &enc]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
        println!("deleting {} in a few seconds", l.root.display());
    } else {
        std::fs::remove_dir_all(&l.root).map_err(|e| e.to_string())?;
        println!("deleted {}", l.root.display());
    }
    Ok(())
}

async fn status(mut args: Vec<String>) -> Result<(), String> {
    let root = crate::take_flag(&mut args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root);
    let l = Layout::new(root);
    let cfg = l.config()?;
    let (running, detail) = status_raw(&l);
    println!("folder:   {}", l.root.display());
    println!("version:  {} (files)", l.installed_version().unwrap_or_else(|| "?".into()));
    println!("role:     {} ({})", cfg.role, cfg.name);
    println!("address:  {}", cfg.local_url());
    println!("service:  {} - {detail}", if running { "running" } else { "stopped" });
    match running_version(&cfg).await {
        Some(v) => println!("answers:  yes, version {v}"),
        None => println!("answers:  no"),
    }
    println!("previous: {}", std::fs::read_to_string(l.prev().join("VERSION")).map(|s| s.trim().to_owned()).unwrap_or_else(|_| "none".into()));
    println!("log:      {}", l.logs().join("server.log").display());
    Ok(())
}

/// The service entry: start `onehall-server` with the configured arguments,
/// environment and log. On Unix this replaces the process.
async fn run(mut args: Vec<String>) -> Result<(), String> {
    let root = crate::take_flag(&mut args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root);
    let l = Layout::new(root);
    let cfg = l.config()?;
    std::fs::create_dir_all(l.logs()).map_err(|e| e.to_string())?;
    let log_path = l.logs().join("server.log");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 20 << 20) {
        let _ = std::fs::rename(&log_path, l.logs().join("server.log.1"));
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| e.to_string())?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    let server = l.exe("onehall-server");
    let mut cmd = std::process::Command::new(&server);
    cmd.args(cfg.server_args(&l)).current_dir(&l.root).stdin(Stdio::null()).stdout(log).stderr(log2);
    if !cfg.path.is_empty() {
        cmd.env("PATH", &cfg.path);
    }
    cmd.envs(&cfg.env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        Err(format!("cannot start {}: {e}", server.display()))
    }
    #[cfg(not(unix))]
    {
        // The Job Object kills the server if this process is stopped.
        let group = onehall_exec::process::NativeGroup::new().map_err(|e| e.to_string())?;
        let mut tcmd = tokio::process::Command::from(cmd);
        let mut child = group.spawn(&mut tcmd).map_err(|e| format!("cannot start {}: {e}", server.display()))?;
        let status = child.wait().await.map_err(|e| e.to_string())?;
        drop(group);
        std::process::exit(status.code().unwrap_or(1));
    }
}

pub async fn dispatch(mut args: Vec<String>) -> i32 {
    let Some(action) = (!args.is_empty()).then(|| args.remove(0)) else { crate::usage() };
    let result = match action.as_str() {
        "install" => install(args).await,
        "uninstall" => uninstall(args).await,
        "status" => status(args).await,
        "run" => run(args).await,
        "start" | "stop" | "restart" => {
            let l = Layout::new(crate::take_flag(&mut args, "--root").map(PathBuf::from).unwrap_or_else(crate::layout::default_root));
            match action.as_str() {
                "start" => match start(&l) {
                    Ok(()) => match l.config() {
                        Ok(cfg) => wait_ready(&cfg, 40).await.map(|v| println!("running (version {v})")).ok_or_else(|| "the service did not answer within 40 s".to_owned()),
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                },
                "stop" => stop(&l).map(|_| println!("stopped")),
                _ => stop(&l).and_then(|_| start(&l)).map(|_| println!("restarted")),
            }
        }
        _ => crate::usage(),
    };
    match result {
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

    fn l() -> Layout {
        Layout::new(PathBuf::from("/home/u/Library/Application Support/OneHall Hall"))
    }

    #[test]
    fn plist_runs_at_login_and_keeps_the_service_alive() {
        let p = mac_plist(&l()).replace('\\', "/");
        assert!(p.contains("<key>RunAtLoad</key><true/>") && p.contains("<key>KeepAlive</key><true/>"));
        assert!(p.contains("OneHall Hall/bin/onehall"));
        assert!(p.contains("<string>service</string><string>run</string>"));
        assert!(!p.contains("&&"));
    }

    #[test]
    fn plist_escapes_xml() {
        let p = mac_plist(&Layout::new(PathBuf::from("/a&b/<c>")));
        assert!(p.contains("/a&amp;b/&lt;c&gt;"));
    }

    #[test]
    fn unit_quotes_paths_with_spaces() {
        let u = systemd_unit(&Layout::new(PathBuf::from("/home/u/my dir"))).replace("\\\\", "/");
        assert!(u.contains("ExecStart=\"/home/u/my dir/bin/onehall"));
        assert!(u.contains("WorkingDirectory=/home/u/my dir\n"), "no quotes: older systemd rejects them");
        assert!(u.contains("WantedBy=default.target") && u.contains("Restart=on-failure"));
    }

    #[test]
    fn windows_task_runs_at_logon_for_the_normal_user_only_when_logged_on() {
        let s = windows_register_script(&Layout::new(PathBuf::from("C:\\Users\\J\\AppData\\Local\\OneHall")));
        assert!(s.contains("-AtLogOn") && s.contains("-LogonType Interactive") && s.contains("-RunLevel Limited"));
        assert!(s.contains("conhost.exe") && s.contains("--headless"));
        assert!(s.contains("service run --root"));
        assert!(!s.contains("-RunLevel Highest") && !s.contains("S4U"));
    }

    #[test]
    fn install_flags_are_parsed_with_safe_defaults() {
        let mut a: Vec<String> = ["--role", "hq", "--host", "192.0.2.1", "--env", "A=b", "--root", "/tmp/x"].iter().map(|s| s.to_string()).collect();
        let o = parse_install(&mut a).unwrap();
        assert_eq!((o.cfg.role.as_str(), o.cfg.name.as_str(), o.cfg.port), ("hq", "hq", 47700));
        assert_eq!(o.cfg.env.get("A").map(String::as_str), Some("b"));
        assert!(!o.cfg.allow_any_host);
        let mut bad: Vec<String> = ["--role", "x"].iter().map(|s| s.to_string()).collect();
        assert!(parse_install(&mut bad).is_err());
        let mut extra: Vec<String> = vec!["--bogus".into()];
        assert!(parse_install(&mut extra).is_err());
    }

    #[test]
    fn an_existing_foreign_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("something"), "x").unwrap();
        assert!(non_empty_dir(dir.path()));
        assert!(!dir.path().join("service.json").is_file());
    }
}
