// 来源：feat/hall 62e8bdb4c src-tauri/src/commands/folders.rs (open_no_follow)
//! Small file helpers.
use std::path::Path;

/// `canonicalize` on Windows returns the `\\?\C:\dir` form. Agents and many tools
/// choke on that form, so drop the prefix when a plain drive path means the
/// same thing. Other platforms return the path unchanged.
pub fn plain_path(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
                return std::path::PathBuf::from(rest);
            }
        }
    }
    path
}

/// Length of a file, read from an open handle. On Windows a directory-entry
/// length (`fs::metadata` by path) can lag behind a file that is still being
/// written, which would make a resumed transfer start at the wrong offset.
pub fn file_len(path: &Path) -> Option<u64> {
    std::fs::File::open(path).ok()?.metadata().ok().map(|m| m.len())
}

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

/// Windows owner-only directory for exchange storage: the directory gets a
/// protected DACL (no inherited entries) that grants full control to the
/// owner only, and children created later inherit it.
#[cfg(windows)]
#[derive(Debug)]
pub struct PreparedDir;

#[cfg(windows)]
pub fn prepare_dir(dir: &Path) -> Result<PreparedDir, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{LocalFree, ERROR_SUCCESS},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let path = wide(dir.as_os_str());
    // Protected, auto-inherited to children: full control for the owner only.
    let sddl = wide(std::ffi::OsStr::new("D:PAI(A;OICI;FA;;;OW)"));
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated strings; the descriptor is freed below.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(format!(
                "cannot build the owner-only ACL: {}",
                std::io::Error::last_os_error()
            ));
        }
        let (mut present, mut defaulted) = (0, 0);
        let mut acl: *mut ACL = std::ptr::null_mut();
        let ok = GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted);
        let result = if ok == 0 || present == 0 {
            ERROR_SUCCESS + 1
        } else {
            SetNamedSecurityInfoW(
                path.as_ptr() as *mut u16,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null_mut(),
            )
        };
        LocalFree(descriptor as _);
        if result != ERROR_SUCCESS {
            return Err(format!("cannot restrict {} to its owner (code {result})", dir.display()));
        }
    }
    Ok(PreparedDir)
}
