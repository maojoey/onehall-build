//! Host-local setup and confirmation. Never mounted in the HTTP router.
use super::{binding, grant, inbox, pull, puller, trust};
use crate::app_error::AppCommandError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    CreateTrust {
        name: String,
        #[serde(rename = "exportPath")]
        export_path: PathBuf,
    },
    ImportCredential {
        #[serde(rename = "branchId")]
        branch_id: String,
        path: PathBuf,
        #[serde(default, rename = "acknowledgeTrustedTransport")]
        acknowledge_trusted_transport: bool,
    },
    ListTrust {},
    RevokeTrust {
        issuer_id: String,
        expected_revision: i64,
    },
    ListInbox {},
    Accept {
        selection: binding::Request,
    },
    Reject {
        issuer_id: String,
        dispatch_id: String,
        expected_revision: i64,
    },
    ListGrants {},
    SaveGrant {
        grant: grant::Save,
    },
    /// Headquarters: make a pull credential for a registered branch and write
    /// it to a protected file. The text never appears in any output.
    CreatePullCredential {
        #[serde(rename = "branchId")]
        branch_id: String,
        #[serde(rename = "exportPath")]
        export_path: PathBuf,
    },
    /// Branch: read that file and remember where headquarters is.
    ImportPullSource {
        #[serde(rename = "issuerId")]
        issuer_id: String,
        #[serde(rename = "baseUrl")]
        base_url: String,
        path: PathBuf,
        #[serde(default, rename = "acknowledgeTrustedTransport")]
        acknowledge_trusted_transport: bool,
    },
    ListPullSources {},
    /// Branch: trust a headquarters that only hands out work by the pull
    /// queue. No secret leaves this computer.
    TrustHeadquarters {
        name: String,
    },
    /// Headquarters: queue one session operation for a branch.
    EnqueuePull {
        #[serde(rename = "branchId")]
        branch_id: String,
        #[serde(rename = "clientId")]
        client_id: String,
        work: pull::Operation,
    },
    ListPullItems {
        #[serde(rename = "branchId")]
        branch_id: String,
    },
    /// Headquarters: whether sessions may send work to branches, and which.
    PeerStatus {},
    PeerEnable {
        enabled: bool,
    },
    PeerAllowSession {
        #[serde(rename = "conversationId")]
        conversation_id: i32,
        allowed: bool,
    },
}
// No Serialize/Debug: only the protected file and private DB see this value.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CredentialFile {
    version: u32,
    issuer_id: String,
    secret: String,
}
fn invalid() -> AppCommandError {
    AppCommandError::invalid_input("Invalid local dispatch request")
}
fn file_error() -> AppCommandError {
    AppCommandError::permission_denied(
        "Credential file must be a new or existing protected regular file owned by this user",
    )
}
fn storage(_: impl std::fmt::Display) -> AppCommandError {
    AppCommandError::io_error("Local dispatch storage is unavailable")
}
fn sql(q: &str, v: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, q, v)
}
pub fn parse_input(bytes: &[u8]) -> Result<Request, AppCommandError> {
    if bytes.len() > 16 * 1024 {
        return Err(invalid());
    }
    serde_json::from_slice(bytes).map_err(|_| invalid())
}
pub async fn execute_json(db: &DatabaseConnection, bytes: &[u8]) -> Result<Value, AppCommandError> {
    execute(db, parse_input(bytes)?).await
}

#[cfg(unix)]
fn protected_open(path: &Path, create: bool) -> Result<File, AppCommandError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut options = OpenOptions::new();
    options
        .read(!create)
        .write(create)
        .create_new(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path).map_err(|_| file_error())?;
    let metadata = file.metadata().map_err(|_| file_error())?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(file_error());
    }
    Ok(file)
}
#[cfg(windows)]
fn protected_open(path: &Path, create: bool) -> Result<File, AppCommandError> {
    // Credential files must remain exclusive for the entire read/write.
    windows_protected_open(path, create, 0)
}
#[cfg(windows)]
fn windows_protected_open(
    path: &Path,
    create: bool,
    share_mode: u32,
) -> Result<File, AppCommandError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    // The parent must already be private BEFORE create_new inherits its ACL.
    // No secret is written to a file created under an unverified directory.
    windows_acl(path.parent().ok_or_else(file_error)?)?;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & 0x400 != 0) {
        return Err(file_error());
    }
    let mut options = OpenOptions::new();
    options
        .read(!create)
        .write(create)
        .create_new(create)
        .share_mode(share_mode)
        .custom_flags(0x00200000); // OPEN_REPARSE_POINT
    let file = options.open(path).map_err(|_| file_error())?;
    let metadata = file.metadata().map_err(|_| file_error())?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err(file_error());
    }
    windows_acl(path)?;
    Ok(file)
}
#[cfg(windows)]
fn windows_acl(path: &Path) -> Result<(), AppCommandError> {
    use std::os::windows::process::CommandExt;
    // Fixed script, path supplied through environment, never interpreted as code.
    // Allow only current user and SYSTEM; reject broad, inherited or custom ACLs.
    let script = r#"$ErrorActionPreference='Stop'; $u=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $a=Get-Acl -LiteralPath $env:ONEHALL_CREDENTIAL_PATH; if ($a.Owner -ne [Security.Principal.WindowsIdentity]::GetCurrent().Name -and $a.Owner -ne $u) { exit 2 }; $r=$a.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier]); if ($r.Count -eq 0) { exit 2 }; foreach($x in $r) { if ($x.AccessControlType -eq 'Allow' -and $x.IdentityReference.Value -ne $u -and $x.IdentityReference.Value -ne 'S-1-5-18' -and $x.IdentityReference.Value -ne 'S-1-5-32-544') { exit 2 } }; exit 0"#;
    let status = std::process::Command::new("powershell.exe")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW; match process::configure_std_command.
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("ONEHALL_CREDENTIAL_PATH", path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| file_error())?;
    if !status.success() {
        return Err(file_error());
    }
    Ok(())
}
/// A regular file, not a link, read as it is.
fn copied_open(path: &Path) -> Result<File, AppCommandError> {
    if !path.is_absolute()
        || !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
    {
        return Err(file_error());
    }
    let file = File::open(path).map_err(|_| file_error())?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(file_error());
    }
    Ok(file)
}
#[cfg(not(any(unix, windows)))]
fn protected_open(_: &Path, _: bool) -> Result<File, AppCommandError> {
    Err(file_error())
}

async fn export(
    db: &DatabaseConnection,
    name: &str,
    path: &Path,
) -> Result<Value, AppCommandError> {
    if !path.is_absolute() {
        return Err(file_error());
    }
    let mut file = protected_open(path, true)?;
    let registration = match trust::create_local(db, name).await {
        Ok(v) => v,
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
    };
    let packet =
        json!({"version":1,"issuerId":registration.issuer_id,"secret":registration.secret});
    let written = serde_json::to_vec(&packet)
        .map_err(storage)
        .and_then(|bytes| {
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| file_error())
        });
    if let Err(e) = written {
        // Revocation must succeed before reporting the failed export.
        trust::revoke_local(db, &registration.issuer_id, 1).await?;
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(json!({"issuerId":registration.issuer_id,"enabled":true,"revision":1}))
}
async fn import(
    db: &DatabaseConnection,
    branch: &str,
    path: &Path,
    acknowledge: bool,
) -> Result<Value, AppCommandError> {
    super::service::validate_uuid(branch)?;
    let mut bytes = Vec::new();
    protected_open(path, false)?
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| file_error())?;
    if bytes.len() > 4096 {
        return Err(file_error());
    }
    let packet: CredentialFile = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    super::service::validate_uuid(&packet.issuer_id)?;
    if packet.version != 1
        || packet.secret.len() != 43
        || URL_SAFE_NO_PAD
            .decode(&packet.secret)
            .map_or(true, |v| v.len() != 32)
    {
        return Err(invalid());
    }
    let target=db.query_one(sql("SELECT r.base_url FROM hall_branch b JOIN remote_workspace_connection r ON r.id=b.connection_id WHERE b.id=? AND b.enabled=1",vec![branch.into()])).await.map_err(storage)?.ok_or_else(||AppCommandError::permission_denied("Branch is unavailable or disabled"))?;
    let endpoint: String = target.try_get("", "base_url").map_err(storage)?;
    let endpoint = super::service::validate_endpoint(&endpoint)?;
    let url = reqwest::Url::parse(&endpoint).map_err(|_| invalid())?;
    if url.scheme() != "https" && !acknowledge {
        return Err(AppCommandError::permission_denied(
            "Confirm trusted encrypted transport for this registered endpoint",
        ));
    }
    let changed=db.execute(sql("INSERT INTO hall_branch_dispatch_credential(branch_id,issuer_id,secret,endpoint) SELECT ?,?,?,? WHERE EXISTS (SELECT 1 FROM hall_branch b JOIN remote_workspace_connection r ON r.id=b.connection_id WHERE b.id=? AND b.enabled=1 AND r.base_url=?) ON CONFLICT(branch_id) DO UPDATE SET issuer_id=excluded.issuer_id,secret=excluded.secret,endpoint=excluded.endpoint",vec![branch.into(),packet.issuer_id.clone().into(),packet.secret.into(),endpoint.clone().into(),branch.into(),endpoint.into()])).await.map_err(storage)?;
    if changed.rows_affected() != 1 {
        return Err(AppCommandError::permission_denied(
            "Branch changed; retry credential import",
        ));
    }
    Ok(json!({"branchId":branch,"issuerId":packet.issuer_id,"imported":true}))
}
async fn export_pull(
    db: &DatabaseConnection,
    branch: &str,
    path: &Path,
) -> Result<Value, AppCommandError> {
    super::service::validate_uuid(branch)?;
    let file = create_pull_file(path)?;
    let credential = match pull::create_credential(db, branch).await {
        Ok(v) => v,
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
    };
    if let Err(e) = finish_pull_file(file, path, &credential.branch_id, &credential.secret) {
        // A credential nobody received must not stay valid: replace it unseen.
        let _ = pull::create_credential(db, branch).await;
        return Err(e);
    }
    Ok(json!({"branchId":branch,"created":true}))
}
/// A new file only this user can read, made before any credential exists so
/// a bad place fails first.
pub(crate) fn create_pull_file(path: &Path) -> Result<File, AppCommandError> {
    if !path.is_absolute() {
        return Err(file_error());
    }
    protected_open(path, true)
}
/// Writes the credential a branch imports; on failure the file is removed.
pub(crate) fn finish_pull_file(
    mut file: File,
    path: &Path,
    branch_id: &str,
    secret: &str,
) -> Result<(), AppCommandError> {
    let packet = json!({"version":1,"branchId":branch_id,"secret":secret});
    let written = serde_json::to_vec(&packet)
        .map_err(storage)
        .and_then(|bytes| {
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| file_error())
        });
    if written.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    written
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PullFile {
    version: u32,
    branch_id: String,
    secret: String,
}
async fn import_pull(
    db: &DatabaseConnection,
    issuer: &str,
    base_url: &str,
    path: &Path,
    acknowledge: bool,
    copied: bool,
) -> Result<Value, AppCommandError> {
    let mut bytes = Vec::new();
    // A file carried over from headquarters by hand loses its private mode on
    // the way, so the desktop accepts any regular file of this user's. The
    // command line keeps asking for a protected one.
    let file = if copied {
        copied_open(path)?
    } else {
        protected_open(path, false)?
    };
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| file_error())?;
    if bytes.len() > 4096 {
        return Err(file_error());
    }
    let packet: PullFile = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let endpoint = super::service::validate_endpoint(base_url)?;
    let url = reqwest::Url::parse(&endpoint).map_err(|_| invalid())?;
    if packet.version != 1 {
        return Err(invalid());
    }
    if url.scheme() != "https" && !acknowledge {
        return Err(AppCommandError::permission_denied(
            "Confirm trusted encrypted transport for this headquarters address",
        ));
    }
    let source = puller::save_source(
        db,
        puller::SaveSource {
            issuer_id: issuer.into(),
            base_url: endpoint,
            branch_id: packet.branch_id,
            secret: packet.secret,
        },
    )
    .await?;
    serde_json::to_value(source).map_err(storage)
}
pub async fn execute(db: &DatabaseConnection, request: Request) -> Result<Value, AppCommandError> {
    match request {
        Request::CreateTrust { name, export_path } => export(db, &name, &export_path).await,
        Request::ImportCredential {
            branch_id,
            path,
            acknowledge_trusted_transport,
        } => import(db, &branch_id, &path, acknowledge_trusted_transport).await,
        Request::ListTrust {} => {
            serde_json::to_value(trust::list_local(db).await?).map_err(storage)
        }
        Request::RevokeTrust {
            issuer_id,
            expected_revision,
        } => {
            trust::revoke_local(db, &issuer_id, expected_revision).await?;
            Ok(json!({"revoked":true}))
        }
        Request::Accept { selection } => {
            serde_json::to_value(binding::accept_local(db, selection).await?).map_err(storage)
        }
        Request::Reject {
            issuer_id,
            dispatch_id,
            expected_revision,
        } => serde_json::to_value(
            inbox::decide(
                db,
                &issuer_id,
                &dispatch_id,
                expected_revision,
                inbox::Decision::Reject,
            )
            .await?,
        )
        .map_err(storage),
        // Senders are the trusted headquarters (names and ids only, no secrets).
        Request::ListGrants {} => Ok(json!({
            "grants": grant::list(db).await?,
            "runs": grant::runs(db).await?,
            "senders": trust::list_local(db).await?,
        })),
        Request::SaveGrant { grant: g } => {
            serde_json::to_value(grant::save(db, g).await?).map_err(storage)
        }
        Request::CreatePullCredential {
            branch_id,
            export_path,
        } => export_pull(db, &branch_id, &export_path).await,
        Request::ImportPullSource {
            issuer_id,
            base_url,
            path,
            acknowledge_trusted_transport,
        } => {
            import_pull(
                db,
                &issuer_id,
                &base_url,
                &path,
                acknowledge_trusted_transport,
                false,
            )
            .await
        }
        Request::TrustHeadquarters { name } => {
            let registration = trust::create_local(db, &name).await?;
            Ok(json!({"issuerId":registration.issuer_id,"enabled":true,"revision":1}))
        }
        Request::ListPullSources {} => {
            serde_json::to_value(puller::list_sources(db).await?).map_err(storage)
        }
        Request::EnqueuePull {
            branch_id,
            client_id,
            work,
        } => Ok(pull::enqueue(db, &branch_id, &client_id, work).await?.json()),
        Request::ListPullItems { branch_id } => {
            super::service::validate_uuid(&branch_id)?;
            Ok(json!(pull::items(db, &branch_id, 100)
                .await?
                .iter()
                .map(pull::ItemView::json)
                .collect::<Vec<_>>()))
        }
        Request::PeerStatus {} => crate::hall::peer::status(db).await,
        Request::PeerEnable { enabled } => crate::hall::peer::set_enabled(db, enabled).await,
        Request::PeerAllowSession {
            conversation_id,
            allowed,
        } => crate::hall::peer::allow_session(db, conversation_id, allowed).await,
        Request::ListInbox {} => {
            let rows=db.query_all(sql("SELECT issuer_id,dispatch_id FROM hall_branch_inbox ORDER BY created_at,dispatch_id LIMIT 1000",vec![])).await.map_err(storage)?;
            let mut result = Vec::with_capacity(rows.len());
            for row in rows {
                let issuer: String = row.try_get("", "issuer_id").map_err(storage)?;
                let dispatch: String = row.try_get("", "dispatch_id").map_err(storage)?;
                let mut detail = serde_json::to_value(inbox::get(db, &issuer, &dispatch).await?)
                    .map_err(storage)?;
                detail["taskId"] = json!(binding::task_id(db, &issuer, &dispatch).await?);
                // v2 items show what the operator is accepting: input names,
                // sizes and output slots. A manifest failing its digest is an error.
                if let Some(manifest) =
                    crate::hall::exchange::review::for_dispatch(db, &issuer, &dispatch).await?
                {
                    detail["exchangeManifest"] = serde_json::to_value(manifest).map_err(storage)?;
                }
                result.push(detail);
            }
            Ok(json!(result))
        }
    }
}
#[cfg(feature = "tauri-runtime")]
#[tauri::command]
pub async fn hall_dispatch_local(
    window: tauri::WebviewWindow,
    db: tauri::State<'_, crate::db::AppDatabase>,
    request: Request,
) -> Result<Value, AppCommandError> {
    let url = window
        .url()
        .map_err(|_| AppCommandError::permission_denied("Unable to verify local desktop"))?;
    crate::update::desktop_auth::validate_window(window.label(), &url)
        .map_err(AppCommandError::permission_denied)?;
    // Desktop exposes local decisions and the pull pairing, whose secrets go
    // file to file and never through the page. Push-dispatch credentials
    // remain stdin/file setup.
    if !matches!(
        request,
        Request::ListInbox {}
            | Request::Accept { .. }
            | Request::Reject { .. }
            | Request::ListGrants {}
            | Request::SaveGrant { .. }
            | Request::ListPullSources {}
            | Request::TrustHeadquarters { .. }
            | Request::ImportPullSource { .. }
            | Request::CreatePullCredential { .. }
            | Request::EnqueuePull { .. }
            | Request::ListPullItems { .. }
            | Request::PeerStatus {}
            | Request::PeerEnable { .. }
            | Request::PeerAllowSession { .. }
    ) {
        return Err(AppCommandError::permission_denied(
            "Credential setup requires the local CLI",
        ));
    }
    if let Request::ImportPullSource {
        issuer_id,
        base_url,
        path,
        acknowledge_trusted_transport,
    } = request
    {
        return import_pull(
            &db.conn,
            &issuer_id,
            &base_url,
            &path,
            acknowledge_trusted_transport,
            true,
        )
        .await;
    }
    execute(&db.conn, request).await
}

/// CLI-only preflight before initializing the DB. Existing storage is never
/// chmodded implicitly. Newly created storage is private before opening SQLite.
pub fn prepare_database(data_dir: &Path, database_name: &str) -> Result<(), AppCommandError> {
    if !data_dir.is_absolute()
        || data_dir
            .ancestors()
            .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
    {
        return Err(file_error());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if !data_dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(data_dir)
                .map_err(|_| file_error())?;
        }
        let metadata = std::fs::symlink_metadata(data_dir).map_err(|_| file_error())?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.permissions().mode() & 0o777 != 0o700
        {
            return Err(file_error());
        }
    }
    #[cfg(windows)]
    {
        if !data_dir.is_dir() {
            return Err(file_error());
        }
        windows_acl(data_dir)?;
    }
    let path = data_dir.join(database_name);
    let create = !path.try_exists().map_err(|_| file_error())?;
    #[cfg(windows)]
    // SQLite keeps read/write handles open while the server is running. Share
    // those accesses only for DB preflight; retain ACL/reparse/owner checks and
    // exclude FILE_SHARE_DELETE so the file cannot be replaced during validation.
    let file = windows_protected_open(&path, create, 0x1 | 0x2)?;
    #[cfg(not(windows))]
    let file = protected_open(&path, create)?;
    drop(file);
    Ok(())
}

#[cfg(all(test, unix))]
mod pairing_tests {
    use super::*;
    use crate::db::test_helpers::fresh_in_memory_db;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn a_hand_copied_connection_file_pairs_from_the_desktop_only() {
        let db = fresh_in_memory_db().await.conn.clone();
        let dir = tempfile::tempdir().unwrap();
        let trusted = execute_json(&db, br#"{"action":"trust_headquarters","name":"HQ"}"#)
            .await
            .unwrap();
        let issuer = trusted["issuerId"].as_str().unwrap().to_owned();
        let branch = uuid::Uuid::new_v4().to_string();
        let path = dir.path().join("hq.onehall");
        // What headquarters wrote, after a trip that left it readable by others.
        let file = create_pull_file(&path).unwrap();
        finish_pull_file(file, &path, &branch, &"s".repeat(43)).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // The command line still insists on a private file.
        assert!(import_pull(&db, &issuer, "https://hq.example", &path, false, false)
            .await
            .is_err());
        let saved = import_pull(&db, &issuer, "https://hq.example", &path, false, true)
            .await
            .unwrap();
        assert_eq!(saved["branchId"], branch);
        assert!(!saved.to_string().contains(&"s".repeat(43)));

        // Never through a link, never over plain http without saying so.
        let link = dir.path().join("link.onehall");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(import_pull(&db, &issuer, "https://hq.example", &link, false, true)
            .await
            .is_err());
        assert!(import_pull(&db, &issuer, "http://hq.example", &path, false, true)
            .await
            .is_err());
        // An existing file is never overwritten.
        assert!(create_pull_file(&path).is_err());
    }
}
