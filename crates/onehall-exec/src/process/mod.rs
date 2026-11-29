//! Process isolation for one run (design 1.6 #1).
//!
//! Every process of a run lives in one [`NativeGroup`]: a process group on
//! macOS and Linux, a Job Object on Windows. Cancelling the group kills the
//! whole run, not only the adapter. Unix groups are best effort: a child that
//! calls `setsid` leaves the group and is not seen; the observation says so.
//!
//! Source: feat/hall 62e8bdb4c `hall/tasks/runtime/exit/{macos,windows,process,
//! platform}.rs`. The Linux cgroup and the native probe were not carried over
//! (decision record 3: personal use, no sandbox).
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
pub use unix::NativeGroup;
#[cfg(windows)]
pub use windows::NativeGroup;

mod birth;
pub use birth::{birth, Birth};

/// Writes the identities of a run's leader processes where a restarted
/// server can read them (`pid start fraction`, one per line). Written whole,
/// then renamed over the old file.
pub fn save_leaders(path: &std::path::Path, leaders: &[Birth]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text: String = leaders.iter().map(|b| format!("{} {} {}\n", b.pid, b.start, b.fraction)).collect();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// What [`save_leaders`] wrote; `None` when there is no readable record.
pub fn load_leaders(path: &std::path::Path) -> Option<Vec<Birth>> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .map(|line| {
            let mut it = line.split_whitespace();
            Some(Birth { pid: it.next()?.parse().ok()?, start: it.next()?.parse().ok()?, fraction: it.next()?.parse().ok()? })
        })
        .collect()
}

/// After a restart: make sure nothing of a run whose leaders were recorded is
/// left, and say whether that is now certain. Nothing is signalled by a bare
/// pid: a pid whose start time differs is somebody else's process.
pub fn recover_leaders(leaders: &[Birth]) -> bool {
    #[cfg(unix)]
    {
        let group = NativeGroup::from_leaders(leaders.to_vec());
        let _ = group.kill_all();
        for _ in 0..40 {
            if !group.any_alive() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        !group.any_alive()
    }
    #[cfg(windows)]
    {
        // The run's Job Object kills everything in it when the server that
        // owned it ends, so a leader that is still there means the server
        // is not gone: not certain.
        leaders.iter().all(|l| birth(l.pid) != Some(*l))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = leaders;
        false
    }
}

/// Which mechanism contains a run; goes into the exit observation.
pub fn coverage() -> &'static str {
    if cfg!(windows) {
        "windows_job_object"
    } else if cfg!(target_os = "macos") {
        "macos_process_group_best_effort"
    } else {
        "unix_process_group_best_effort"
    }
}

/// `tokio::process::Command` with the flags every launch needs.
pub fn tokio_command<S: AsRef<OsStr>>(program: S) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

/// First `name` on PATH (with `.cmd`/`.exe` on Windows).
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    // On Windows an extensionless `npm` next to `npm.cmd` is a shell script
    // that cannot be executed; only try the bare name when it has an extension.
    let suffixes: &[&str] = if !cfg!(windows) {
        &[""]
    } else if Path::new(name).extension().is_some() {
        &[""]
    } else {
        &[".exe", ".cmd"]
    };
    std::env::split_paths(&path).find_map(|dir| {
        suffixes
            .iter()
            .map(|s| dir.join(format!("{name}{s}")))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests;
