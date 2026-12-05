#[cfg(any(target_os = "macos", windows))]
use sha2::{Digest, Sha256};
#[cfg(any(target_os = "macos", windows))]
use std::{fs, io, path::Path, process::Command};

#[cfg(any(target_os = "macos", test))]
const MAC_LABEL: &str = "com.onehall.tray";

#[cfg(target_os = "macos")]
use std::path::PathBuf;

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(any(target_os = "macos", windows))]
pub fn install(root: &Path, number: Option<&str>) -> io::Result<()> {
    if !root.join("service.json").is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "找不到一堂安装目录中的 service.json"));
    }
    let root = std::path::absolute(root)?;
    let desktop = root.join("desktop");
    fs::create_dir_all(&desktop)?;
    let _install_lock = crate::lock(&desktop.join("install.lock"))?
        .ok_or_else(|| io::Error::other("正在安装一堂桌面入口"))?;
    let source = std::env::current_exe()?;
    let fingerprint = format!("{:x}", Sha256::digest(fs::read(&source)?));
    let destination = desktop.join(format!("onehall-tray-{}{}", &fingerprint[..16], std::env::consts::EXE_SUFFIX));
    if !destination.exists() {
        let staged = tempfile::NamedTempFile::new_in(&desktop)?;
        fs::copy(&source, staged.path())?;
        staged.persist_noclobber(&destination)?;
    }
    if format!("{:x}", Sha256::digest(fs::read(&destination)?)) != fingerprint {
        return Err(io::Error::other("桌面入口程序校验失败"));
    }
    register(&root, &destination, number)?;
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn mac_plist(root: &str, executable: &str, number: Option<&str>) -> String {
    let xml = |v: &str| v.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let number_args = number.map(|n| format!("<string>--number</string><string>{}</string>", xml(n))).unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{MAC_LABEL}</string>\n<key>ProgramArguments</key><array><string>{}</string><string>--root</string><string>{}</string>{number_args}</array>\n<key>RunAtLoad</key><true/>\n<key>ProcessType</key><string>Interactive</string>\n</dict></plist>\n",
        xml(executable), xml(root)
    )
}

#[cfg(any(windows, test))]
fn windows_command(executable: &str, root: &str, number: Option<&str>) -> Result<String, &'static str> {
    fn argument(value: &str) -> Result<String, &'static str> {
        if value.contains('"') || value.chars().any(char::is_control) {
            return Err("登录项路径含有非法字符");
        }
        let escaped_end = "\\".repeat(value.bytes().rev().take_while(|b| *b == b'\\').count());
        Ok(format!("\"{value}{escaped_end}\""))
    }
    let number = number.map(argument).transpose()?.map(|n| format!(" --number {n}")).unwrap_or_default();
    let command = format!("{} --root {}{number}", argument(executable)?, argument(root)?);
    if command.encode_utf16().count() >= 260 {
        return Err("Windows 登录项路径过长");
    }
    Ok(command)
}

#[cfg(any(target_os = "macos", windows))]
fn run(command: &mut Command) -> io::Result<()> {
    let result = command.output()?;
    if result.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{} 失败（{}）",
        command.get_program().to_string_lossy(),
        result.status
    )))
}

#[cfg(target_os = "macos")]
fn gui() -> io::Result<(PathBuf, String)> {
    let agents = dirs::home_dir().ok_or_else(|| io::Error::other("找不到用户目录"))?
        .join("Library/LaunchAgents");
    let uid = Command::new("/usr/bin/id").arg("-u").output()?;
    if !uid.status.success() {
        return Err(io::Error::other("无法读取用户编号"));
    }
    let uid = String::from_utf8_lossy(&uid.stdout);
    let uid = uid.trim();
    if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::other("无法读取用户编号"));
    }
    Ok((agents.join(format!("{MAC_LABEL}.plist")), format!("gui/{uid}")))
}

#[cfg(target_os = "macos")]
fn register(root: &Path, executable: &Path, number: Option<&str>) -> io::Result<()> {
    use std::io::Write;
    let (plist, domain) = gui()?;
    let parent = plist.parent().expect("LaunchAgents parent");
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(mac_plist(&root.to_string_lossy(), &executable.to_string_lossy(), number).as_bytes())?;
    staged.persist(&plist)?;
    if run(Command::new("/bin/launchctl").args(["print", &domain])).is_ok() {
        let _ = run(Command::new("/bin/launchctl").args(["bootout", &format!("{domain}/{MAC_LABEL}")]));
        run(Command::new("/bin/launchctl").args(["bootstrap", &domain]).arg(&plist))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn unregister() -> io::Result<()> {
    let (plist, domain) = gui()?;
    let _ = run(Command::new("/bin/launchctl").args(["bootout", &format!("{domain}/{MAC_LABEL}")]));
    match fs::remove_file(plist) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(windows)]
fn hidden(name: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(name);
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

#[cfg(windows)]
fn register(root: &Path, executable: &Path, number: Option<&str>) -> io::Result<()> {
    let value = windows_command(&executable.to_string_lossy(), &root.to_string_lossy(), number)
        .map_err(io::Error::other)?;
    run(hidden("reg.exe").args(["add", RUN_KEY, "/v", "OneHallTray", "/t", "REG_SZ", "/d", &value, "/f"]))?;
    let mut tray = Command::new(executable);
    tray.arg("--root").arg(root);
    if let Some(number) = number {
        tray.args(["--number", number]);
    }
    tray.spawn()?;
    Ok(())
}

#[cfg(windows)]
pub fn unregister() -> io::Result<()> {
    if run(hidden("reg.exe").args(["query", RUN_KEY, "/v", "OneHallTray"])).is_err() {
        return Ok(());
    }
    run(hidden("reg.exe").args(["delete", RUN_KEY, "/v", "OneHallTray", "/f"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_escapes_paths_and_only_starts_at_login() {
        let config = mac_plist("/Users/A&B/OneHall", "/Users/A&B/tray", Some("01"));
        assert!(config.contains("/Users/A&amp;B/tray"));
        assert!(config.contains("<string>--root</string><string>/Users/A&amp;B/OneHall</string>"));
        assert!(config.contains("<string>--number</string><string>01</string>"));
        assert!(config.contains("<key>RunAtLoad</key><true/>"));
        assert!(!config.contains("KeepAlive"));
    }

    #[test]
    fn startup_command_keeps_paths_with_spaces_and_trailing_slashes_intact() {
        let command = windows_command(r"C:\Program Files\OneHall Tray.exe", r"C:\Hall Space\", Some("02")).unwrap();
        assert_eq!(command, r#""C:\Program Files\OneHall Tray.exe" --root "C:\Hall Space\\" --number "02""#);
        assert!(windows_command("tray.exe", "a\nb", None).is_err());
    }
}
