// 来源：feat/hall 62e8bdb4c src-tauri/src/commands/folders.rs (open_no_follow)
//! Small file helpers.
use std::path::Path;

/// Opens a file for reading without following a final symlink.
#[cfg(unix)]
pub fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
pub fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_OPEN_REPARSE_POINT opens the reparse point itself instead of
    // following it.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(not(any(unix, windows)))]
pub fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Windows owner-only directory for exchange storage. 0.40.x used Codeg's
/// `cli_run::discovery::prepare_dir` (protected DACL), which is not ported
/// yet, so Windows refuses rather than store files without that protection.
#[cfg(windows)]
#[derive(Debug)]
pub struct PreparedDir;

#[cfg(windows)]
pub fn prepare_dir(_dir: &Path) -> Result<PreparedDir, String> {
    Err("Private exchange storage is not available on Windows yet".into())
}
