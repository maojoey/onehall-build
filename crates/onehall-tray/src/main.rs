#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(any(target_os = "macos", windows, test))]
mod install;
mod status;
#[cfg(any(target_os = "macos", windows))]
mod ui;

use std::{io, path::PathBuf};
#[cfg(any(target_os = "macos", windows, test))]
use std::{fs, fs::File, path::Path};

#[derive(Clone, Copy)]
enum Action {
    Show,
    Status,
    Install,
    Uninstall,
}

struct Options {
    action: Action,
    root: PathBuf,
    number: Option<String>,
}

fn default_root() -> io::Result<PathBuf> {
    if let Some(root) = std::env::var_os("ONEHALL_HOME").filter(|p| !p.is_empty()) {
        return Ok(root.into());
    }
    let base = if cfg!(target_os = "macos") { dirs::home_dir() } else { dirs::data_local_dir() }
        .ok_or_else(|| io::Error::other("找不到用户数据目录"))?;
    Ok(if cfg!(target_os = "macos") {
        base.join("Library/Application Support/OneHall Hall")
    } else if cfg!(windows) {
        base.join("OneHall Hall")
    } else {
        base.join("onehall")
    })
}

fn options() -> io::Result<Option<Options>> {
    let mut args = std::env::args_os().skip(1);
    let mut action = None;
    let mut root = None;
    let mut number = None;
    while let Some(arg) = args.next() {
        let bad = || io::Error::other("请用 onehall-tray --help 查看选项");
        let selected = match arg.to_str() {
            Some("--help") => {
                println!("onehall-tray [--status | --install | --uninstall] [--root 目录] [--number 编号]");
                return Ok(None);
            }
            Some("--version") => {
                println!("onehall-tray {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Some("--root") if root.is_none() => {
                let value = args.next().filter(|v| !v.is_empty()).ok_or_else(bad)?;
                root = Some(value.into());
                continue;
            }
            Some("--number") if number.is_none() => {
                let value = args.next().and_then(|v| v.into_string().ok())
                    .filter(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(bad)?;
                number = Some(value);
                continue;
            }
            Some("--status") => Action::Status,
            Some("--install") => Action::Install,
            Some("--uninstall") => Action::Uninstall,
            _ => return Err(bad()),
        };
        if action.replace(selected).is_some() {
            return Err(bad());
        }
    }
    Ok(Some(Options {
        action: action.unwrap_or(Action::Show),
        root: root.map_or_else(default_root, Ok)?,
        number,
    }))
}

#[cfg(any(target_os = "macos", windows, test))]
fn lock(path: &Path) -> io::Result<Option<File>> {
    let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let Some(options) = options()? else { return Ok(()); };
    match options.action {
        Action::Status => {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let state = runtime.block_on(async {
                Ok::<_, reqwest::Error>(status::read(&status::client()?, &options.root, options.number.as_deref()).await)
            })?;
            println!("{}", serde_json::to_string(&state)?);
        }
        other => desktop(other, options)?,
    }
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn desktop(action: Action, options: Options) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        Action::Install => install::install(&options.root, options.number.as_deref())?,
        Action::Uninstall => install::unregister()?,
        Action::Show => {
            let directory = options.root.join("desktop");
            fs::create_dir_all(&directory)?;
            let Some(instance) = lock(&directory.join("tray.lock"))? else { return Ok(()); };
            ui::run(options, instance)?;
        }
        Action::Status => unreachable!(),
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn desktop(_: Action, _: Options) -> io::Result<()> {
    Err(io::Error::other("桌面入口支持 macOS 和 Windows"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("onehall-tray: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_lock_excludes_a_second_instance_and_releases_on_exit() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("tray.lock");
        let first = lock(&path).unwrap().unwrap();
        assert!(lock(&path).unwrap().is_none());
        drop(first);
        assert!(lock(&path).unwrap().is_some());
    }
}
