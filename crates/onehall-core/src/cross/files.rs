//! Files that travel with a dispatch or a reply: found inside a member's
//! working directory (or among the files this hall already holds), measured
//! and hashed here; the bytes move later, in chunks, under `xfer`.
use super::model::{invalid, FileRef};
use super::xfer::Limits;
use crate::error::HallError;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

pub fn safe_name(raw: &str) -> Option<String> {
    let base = Path::new(raw).file_name()?.to_str()?;
    let ok = (1..=100).contains(&base.len())
        && !base.starts_with('.')
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    ok.then(|| base.to_owned())
}

/// A file to send: where it is, and what it is.
#[derive(Clone, Debug)]
pub struct Source {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

impl Source {
    pub fn into_ref(self, xfer_id: String) -> FileRef {
        FileRef {
            name: self.name,
            path: self.path.to_string_lossy().into_owned(),
            size: self.size,
            sha256: self.sha256,
            xfer_id,
        }
    }
}

/// Reads a file through once: its length and sha256.
pub fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, format!("{:x}", h.finalize())))
}

/// `paths` (absolute, or relative to the first root) that resolve to regular
/// files inside one of `roots`. Symlinks that leave the roots are refused.
pub fn resolve_in(roots: &[PathBuf], paths: &[String]) -> Result<Vec<(String, PathBuf)>, HallError> {
    let roots: Vec<PathBuf> = roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    let first = roots.first().ok_or_else(|| invalid("The working directory is unavailable"))?;
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for raw in paths {
        let joined = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { first.join(raw) };
        let real = joined.canonicalize().map_err(|_| invalid("A file does not exist"))?;
        if !roots.iter().any(|r| real.starts_with(r)) || !real.is_file() {
            return Err(invalid("A file must be a regular file inside the working directory"));
        }
        let name = safe_name(real.file_name().and_then(|n| n.to_str()).unwrap_or(""))
            .ok_or_else(|| invalid("A file name may use letters, digits, . _ - only"))?;
        if !seen.insert(name.clone()) {
            return Err(invalid("Two files share a name"));
        }
        out.push((name, real));
    }
    Ok(out)
}

/// Measures and hashes the files (off the async threads) and applies the
/// limits.
pub async fn describe(files: Vec<(String, PathBuf)>, limits: &Limits) -> Result<Vec<Source>, HallError> {
    if files.len() > limits.max_files {
        return Err(invalid("Too many files"));
    }
    let max = limits.max_file_bytes;
    tokio::task::spawn_blocking(move || {
        files
            .into_iter()
            .map(|(name, path)| {
                let (size, sha256) = hash_file(&path).map_err(|_| invalid("A file could not be read"))?;
                if size > max {
                    return Err(invalid(&format!("A file is larger than the limit of {max} bytes")));
                }
                Ok(Source { name, path, size, sha256 })
            })
            .collect()
    })
    .await
    .map_err(|_| invalid("A file could not be read"))?
}

/// Where files of one request are kept on this host.
pub fn dir_for(data_dir: &Path, side: &str, hall: &str, request_id: &str) -> PathBuf {
    data_dir.join("cross-files").join(side).join(component(hall)).join(component(request_id))
}

/// One path component made of what the peer wrote: never `..`, never a separator.
fn component(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    if s.is_empty() || s.starts_with('.') {
        format!("_{s}")
    } else {
        s
    }
}
