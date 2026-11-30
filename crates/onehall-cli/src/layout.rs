//! Where an installed OneHall lives, and the settings the service runs with.
//!
//! ```text
//! <root>/bin/{onehall,onehall-server,onehall-mcp}   current version
//! <root>/web/                                       current web app
//! <root>/prev/{bin,web,VERSION}                     the version before (rollback)
//! <root>/data/                                      database, tokens, files
//! <root>/logs/server.log
//! <root>/service.json   <root>/VERSION
//! ```
//! The root is new on every platform: it is not used by OneHall 0.40.1 or
//! Codeg (`app.codeg`).
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn default_root() -> PathBuf {
    if let Some(p) = std::env::var_os("ONEHALL_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if cfg!(target_os = "macos") {
        dirs::home_dir().unwrap_or_default().join("Library/Application Support/OneHall Hall")
    } else if cfg!(windows) {
        dirs::data_local_dir().unwrap_or_default().join("OneHall Hall")
    } else {
        dirs::data_local_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share")).join("onehall")
    }
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    pub fn default() -> Self {
        Self::new(default_root())
    }
    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }
    pub fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }
    pub fn web(&self) -> PathBuf {
        self.root.join("web")
    }
    pub fn prev(&self) -> PathBuf {
        self.root.join("prev")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn config_file(&self) -> PathBuf {
        self.root.join("service.json")
    }
    pub fn exe(&self, name: &str) -> PathBuf {
        self.bin().join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    }
    pub fn installed_version(&self) -> Option<String> {
        std::fs::read_to_string(self.root.join("VERSION")).ok().map(|s| s.trim().to_owned())
    }
    pub fn config(&self) -> Result<ServiceConfig, String> {
        let text = std::fs::read_to_string(self.config_file())
            .map_err(|_| format!("OneHall is not installed here ({}); run `onehall service install` first", self.root.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{} is damaged: {e}", self.config_file().display()))
    }
    pub fn save_config(&self, cfg: &ServiceConfig) -> Result<(), String> {
        std::fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
        std::fs::write(self.config_file(), text).map_err(|e| e.to_string())
    }
    /// The owner token the running service accepts (also the web password).
    pub fn token(&self) -> Result<String, String> {
        let t = std::fs::read_to_string(self.data().join("server-token")).map_err(|_| "the service has not created its token yet; start it first".to_owned())?;
        Ok(t.trim().to_owned())
    }
}

/// The settings `service run` starts the server with. No secrets: the token
/// lives in `data/server-token`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ServiceConfig {
    pub role: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub allow_any_host: bool,
    /// `PATH` the server and its agents get (node and npm for the managed adapters).
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub feed: Option<String>,
    #[serde(default)]
    pub codeg_url: Option<String>,
}

impl ServiceConfig {
    /// Where the CLI reaches the running server from this machine.
    pub fn local_url(&self) -> String {
        let host = match self.host.as_str() {
            "0.0.0.0" | "" => "127.0.0.1",
            "::" => "::1",
            h => h,
        };
        if host.contains(':') {
            format!("http://[{host}]:{}", self.port)
        } else {
            format!("http://{host}:{}", self.port)
        }
    }

    /// Arguments of `onehall-server` for this installation.
    pub fn server_args(&self, l: &Layout) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "--data-dir".into(),
            l.data().to_string_lossy().into_owned(),
            "--host".into(),
            self.host.clone(),
            "--port".into(),
            self.port.to_string(),
            "--hall-name".into(),
            self.name.clone(),
            "--role".into(),
            self.role.clone(),
            "--mcp-bin".into(),
            l.exe("onehall-mcp").to_string_lossy().into_owned(),
            "--web-dir".into(),
            l.web().to_string_lossy().into_owned(),
        ];
        if self.allow_any_host {
            a.push("--allow-any-host".into());
        }
        if let Some(u) = &self.codeg_url {
            a.push("--codeg-url".into());
            a.push(u.clone());
        }
        a
    }
}

/// A PATH for a service: what this shell has (minus the old OneHall/Codeg
/// desktop's private dirs), plus the usual places of node and npm.
pub fn service_path(current: &str) -> String {
    let mut seen = Vec::<PathBuf>::new();
    let mut add = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !seen.contains(&p) {
            seen.push(p);
        }
    };
    for p in std::env::split_paths(current) {
        if !p.to_string_lossy().contains("app.codeg") {
            add(p);
        }
    }
    let home = dirs::home_dir().unwrap_or_default();
    if cfg!(unix) {
        for p in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            add(PathBuf::from(p));
        }
        add(home.join(".local/bin"));
    }
    std::env::join_paths(seen).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| current.to_owned())
}

/// A directory that exists and is not empty.
pub fn non_empty_dir(p: &Path) -> bool {
    std::fs::read_dir(p).map(|mut d| d.next().is_some()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ServiceConfig {
        ServiceConfig {
            role: "hq".into(),
            name: "总堂".into(),
            host: "0.0.0.0".into(),
            port: 47700,
            allow_any_host: true,
            path: String::new(),
            env: BTreeMap::new(),
            feed: None,
            codeg_url: None,
        }
    }

    #[test]
    fn the_default_root_is_new_and_not_a_codeg_directory() {
        let r = default_root().to_string_lossy().into_owned();
        assert!(!r.contains("app.codeg") && !r.contains(".codeg"), "{r}");
        assert!(r.to_lowercase().contains("onehall"), "{r}");
    }

    #[test]
    fn server_args_follow_the_layout() {
        let l = Layout::new(PathBuf::from("/r"));
        let a = cfg().server_args(&l);
        assert!(a.windows(2).any(|w| w == ["--port", "47700"]));
        assert!(a.windows(2).any(|w| w[0] == "--data-dir" && w[1].ends_with("data")));
        assert!(a.contains(&"--allow-any-host".to_owned()));
    }

    #[test]
    fn local_url_never_uses_a_wildcard() {
        assert_eq!(cfg().local_url(), "http://127.0.0.1:47700");
        let mut c = cfg();
        c.host = "192.0.2.1".into();
        assert_eq!(c.local_url(), "http://192.0.2.1:47700");
        c.host = "::1".into();
        assert_eq!(c.local_url(), "http://[::1]:47700");
    }

    #[test]
    fn config_round_trips_and_a_missing_one_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("x"));
        assert!(l.config().unwrap_err().contains("service install"));
        l.save_config(&cfg()).unwrap();
        assert_eq!(l.config().unwrap(), cfg());
    }

    #[test]
    fn service_path_drops_codeg_private_dirs_and_duplicates() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let p = service_path(&format!("/a/app.codeg/cli/bin{sep}/n/bin{sep}/n/bin"));
        assert!(!p.contains("app.codeg"));
        assert_eq!(p.matches("/n/bin").count(), 1);
    }
}
