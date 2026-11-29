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

/// Longest file name, in bytes. Below the 255 of common file systems, and
/// the same on every platform so a name valid here is valid on the peer.
pub const MAX_NAME_BYTES: usize = 200;

const RESERVED_CHARS: &str = "<>:\"/\\|?*";
const DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

fn bad_char(c: char) -> bool {
    c.is_control()
        || RESERVED_CHARS.contains(c)
        // Zero-width and bidirectional controls can disguise an extension.
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// `CON`, `nul.txt`, `COM1.tar.gz`: names Windows treats as devices.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    if DEVICE_NAMES.contains(&stem.as_str()) {
        return true;
    }
    (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit()
}

/// A name that is safe on every platform: no separator, no `..`, no control
/// or Windows-reserved character, no device name, no trailing dot or space,
/// not hidden, at most `MAX_NAME_BYTES` bytes. Letters of any language and
/// inner spaces are fine. Returns the base name of `raw` when it passes.
pub fn safe_name(raw: &str) -> Option<String> {
    // Not `Path::file_name`: its idea of a separator differs by platform
    // (`a:b` is a drive on Windows), and a name must be judged the same everywhere.
    let base = raw.rsplit(['/', '\\']).next()?;
    let ok = (1..=MAX_NAME_BYTES).contains(&base.len())
        && !base.starts_with('.')
        && !base.starts_with(' ')
        && !base.ends_with(['.', ' '])
        && !base.chars().any(bad_char)
        && !is_device_name(base);
    ok.then(|| base.to_owned())
}

/// Turns any text into a name `safe_name` accepts: the last path component,
/// bad characters replaced by `_`, a device name prefixed, over-long names
/// shortened on a character boundary with the extension kept.
pub fn sanitize_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base.chars().map(|c| if bad_char(c) { '_' } else { c }).collect();
    s = s.trim_start_matches(['.', ' ']).trim_end_matches(['.', ' ']).to_owned();
    if s.is_empty() || s.chars().all(|c| c == '_') {
        let ext: String = base
            .rsplit('.')
            .next()
            .filter(|e| e.len() <= 8 && *e != base)
            .unwrap_or("")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        s = if ext.is_empty() { "file".into() } else { format!("file.{ext}") };
    }
    if is_device_name(&s) {
        s.insert(0, '_');
    }
    if s.len() > MAX_NAME_BYTES {
        // Keep a short extension; cut the stem on a character boundary.
        let (stem, ext) = match s.rfind('.') {
            Some(i) if i > 0 && s.len() - i <= 16 => (s[..i].to_owned(), s[i..].to_owned()),
            _ => (s.clone(), String::new()),
        };
        let room = MAX_NAME_BYTES - ext.len();
        let mut cut = room.min(stem.len());
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        s = format!("{}{}", stem[..cut].trim_end_matches(['.', ' ']), ext);
    }
    s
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
            .ok_or_else(|| invalid("A file name is not allowed (no path separators, control or reserved characters, device names, or trailing dots)"))?;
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

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn chinese_and_spaces_are_kept() {
        for n in ["报告.txt", "空格 and 中文 名字.txt", "日本語のファイル.md", "Ünïcode café.pdf", "a b.tar.gz"] {
            assert_eq!(safe_name(n).as_deref(), Some(n), "{n}");
            assert_eq!(sanitize_name(n), n, "{n}");
        }
    }

    #[test]
    fn separators_dots_and_controls_are_refused() {
        for n in ["", ".", "..", ".hidden", "a/b", "a\\b", "a\0b", "a\nb", "tab\there", "x\u{202E}txt.exe", "end.", "end ", " lead"] {
            assert_eq!(safe_name(n).as_deref().filter(|s| *s == n), None, "{n:?}");
        }
        // A path keeps only its last component.
        assert_eq!(safe_name("dir/ok.txt").as_deref(), Some("ok.txt"));
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("C:\\Users\\x\\报告.txt"), "报告.txt");
    }

    #[test]
    fn windows_reserved_characters_are_replaced() {
        assert_eq!(sanitize_name("a<b>c:d\"e|f?g*h.txt"), "a_b_c_d_e_f_g_h.txt");
        for n in ["a<b", "a>b", "a:b", "a\"b", "a|b", "a?b", "a*b"] {
            assert!(safe_name(n).is_none(), "{n}");
        }
    }

    #[test]
    fn device_names_are_refused_and_prefixed() {
        for n in ["CON", "con.txt", "NUL", "Aux.tar.gz", "PRN", "COM1", "com9.log", "LPT3.txt", "CON .txt"] {
            assert!(safe_name(n).is_none(), "{n}");
            let c = sanitize_name(n);
            assert!(c.starts_with('_'), "{n} -> {c}");
            assert_eq!(safe_name(&c).as_deref(), Some(c.as_str()));
        }
        assert!(safe_name("console.txt").is_some());
        assert!(safe_name("COM10").is_some());
    }

    #[test]
    fn trailing_dots_and_spaces_are_removed() {
        assert_eq!(sanitize_name("name. . "), "name");
        assert_eq!(sanitize_name("...hidden.txt"), "hidden.txt");
    }

    #[test]
    fn long_names_are_cut_on_a_char_boundary_and_keep_the_extension() {
        let long = format!("{}.txt", "中".repeat(200)); // 600 bytes
        let c = sanitize_name(&long);
        assert!(c.len() <= MAX_NAME_BYTES, "{}", c.len());
        assert!(c.ends_with(".txt"));
        assert!(c.starts_with('中'));
        assert_eq!(safe_name(&c).as_deref(), Some(c.as_str()));
        let ascii = format!("{}.tar.gz", "a".repeat(500));
        let c = sanitize_name(&ascii);
        assert_eq!(c.len(), MAX_NAME_BYTES);
        assert!(c.ends_with(".gz"));
        assert!(safe_name(&"a".repeat(MAX_NAME_BYTES + 1)).is_none());
    }

    #[test]
    fn nothing_usable_becomes_file() {
        assert_eq!(sanitize_name(""), "file");
        assert_eq!(sanitize_name("???"), "file");
        assert_eq!(sanitize_name("***.png"), "___.png");
    }
}
