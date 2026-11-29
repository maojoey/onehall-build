//! Files a browser sends in pieces. An upload is created (name, size), takes
//! chunks at an offset (the bytes land in a partial file whose length is the
//! offset), and is completed (size and sha256 checked). Any of it can be asked
//! again after a drop: `get` says how far the partial file is.
use super::{
    files::{hash_file, Source},
    model::invalid,
    store::{now, sql, storage},
    xfer::Limits,
};
use crate::error::HallError;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult};
use serde::Serialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct Upload {
    pub upload_id: String,
    pub client_key: String,
    pub name: String,
    pub size: i64,
    pub sha256: String,
    #[serde(skip)]
    pub path: String,
    /// `open`, `complete`, `cancelled`.
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}
const COLS: &str = "upload_id,client_key,name,size,sha256,path,status,created_at,updated_at";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadView {
    #[serde(flatten)]
    pub upload: Upload,
    /// Bytes held so far: where the next chunk starts.
    pub offset: u64,
}

pub enum ChunkError {
    NotFound,
    /// The upload is not open any more.
    Closed,
    /// The chunk must start at `offset`.
    Offset(u64),
    Other(HallError),
}

pub struct Uploads {
    db: DatabaseConnection,
    root: PathBuf,
    limits: Limits,
}

/// A file name a peer hall will accept: letters, digits, `.`, `_`, `-`.
pub fn clean_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    while s.contains("__") {
        s = s.replace("__", "_");
    }
    while s.starts_with('.') {
        s.remove(0);
    }
    s.truncate(100);
    if s.is_empty() || s.chars().all(|c| c == '_') {
        // Keep an extension so the kind of file survives.
        let ext: String = base.rsplit('.').next().filter(|e| e.len() <= 8 && *e != base).unwrap_or("").chars().filter(char::is_ascii_alphanumeric).collect();
        s = if ext.is_empty() { "file".into() } else { format!("file.{ext}") };
    }
    s
}

impl Uploads {
    pub fn new(db: DatabaseConnection, data_dir: &std::path::Path, limits: Limits) -> Self {
        Self { db, root: data_dir.join("uploads"), limits }
    }
    pub fn max_bytes(&self) -> u64 {
        self.limits.max_file_bytes
    }
    fn part(&self, id: &str) -> PathBuf {
        self.root.join(id).join("part")
    }
    fn view(&self, u: Upload) -> UploadView {
        let offset = match u.status.as_str() {
            "complete" => u.size.max(0) as u64,
            "open" => std::fs::metadata(self.part(&u.upload_id)).map(|m| m.len()).unwrap_or(0),
            _ => 0,
        };
        UploadView { upload: u, offset }
    }

    async fn row(&self, id: &str) -> Result<Option<Upload>, HallError> {
        Upload::find_by_statement(sql(&format!("SELECT {COLS} FROM hall_upload WHERE upload_id=?"), vec![id.into()]))
            .one(&self.db)
            .await
            .map_err(storage)
    }

    /// A new upload, or the open one this `client_key` already has (the page
    /// came back after a reload).
    pub async fn create(&self, name: &str, size: u64, sha256: &str, client_key: &str) -> Result<UploadView, HallError> {
        if size > self.limits.max_file_bytes {
            return Err(invalid(&format!("The file is larger than the limit of {} bytes", self.limits.max_file_bytes)));
        }
        let name = clean_name(name);
        let sha = sha256.trim().to_ascii_lowercase();
        if !sha.is_empty() && !(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(invalid("The sha256 is not valid"));
        }
        if client_key.len() > 200 {
            return Err(invalid("The client key is too long"));
        }
        if !client_key.is_empty() {
            let found = Upload::find_by_statement(sql(
                &format!("SELECT {COLS} FROM hall_upload WHERE client_key=? AND name=? AND size=? AND status='open' ORDER BY created_at DESC LIMIT 1"),
                vec![client_key.into(), name.clone().into(), (size as i64).into()],
            ))
            .one(&self.db)
            .await
            .map_err(storage)?;
            if let Some(u) = found {
                return Ok(self.view(u));
            }
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let path = self.root.join(&id).join(&name);
        std::fs::create_dir_all(self.root.join(&id)).map_err(HallError::io)?;
        let t = now();
        self.db
            .execute(sql(
                "INSERT INTO hall_upload(upload_id,client_key,name,size,sha256,path,status,created_at,updated_at) VALUES(?,?,?,?,?,?,'open',?,?)",
                vec![id.clone().into(), client_key.into(), name.into(), (size as i64).into(), sha.into(), path.to_string_lossy().into_owned().into(), t.clone().into(), t.into()],
            ))
            .await
            .map_err(storage)?;
        Ok(self.view(self.row(&id).await?.ok_or_else(|| storage("upload"))?))
    }

    pub async fn get(&self, id: &str) -> Result<Option<UploadView>, HallError> {
        Ok(self.row(id).await?.map(|u| self.view(u)))
    }

    /// The partial file, ready to take bytes at `offset` (which must be its
    /// length). The caller writes at most `size - offset` bytes.
    pub async fn begin_chunk(&self, id: &str, offset: u64) -> Result<(tokio::fs::File, UploadView), ChunkError> {
        let Some(u) = self.row(id).await.map_err(ChunkError::Other)? else { return Err(ChunkError::NotFound) };
        if u.status != "open" {
            return Err(ChunkError::Closed);
        }
        let v = self.view(u);
        if v.offset != offset {
            return Err(ChunkError::Offset(v.offset));
        }
        let part = self.part(id);
        if let Some(dir) = part.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(|e| ChunkError::Other(HallError::io(e)))?;
        }
        // Written at its own position, not appended: a write left over from a
        // dropped earlier request may still land, and it carries the same bytes
        // for the same positions, so it can only repeat what is there.
        let mut f = tokio::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&part).await.map_err(|e| ChunkError::Other(HallError::io(e)))?;
        tokio::io::AsyncSeekExt::seek(&mut f, std::io::SeekFrom::Start(offset)).await.map_err(|e| ChunkError::Other(HallError::io(e)))?;
        let _ = self.db.execute(sql("UPDATE hall_upload SET updated_at=? WHERE upload_id=?", vec![now().into(), id.into()])).await;
        Ok((f, v))
    }

    /// Checks the whole file and puts it in place.
    pub async fn complete(&self, id: &str) -> Result<UploadView, ChunkError> {
        let Some(u) = self.row(id).await.map_err(ChunkError::Other)? else { return Err(ChunkError::NotFound) };
        match u.status.as_str() {
            "complete" => return Ok(self.view(u)),
            "open" => {}
            _ => return Err(ChunkError::Closed),
        }
        let part = self.part(id);
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if have != u.size.max(0) as u64 {
            return Err(ChunkError::Offset(have));
        }
        let p2 = part.clone();
        let (len, sha) = tokio::task::spawn_blocking(move || hash_file(&p2))
            .await
            .map_err(|_| ChunkError::Other(HallError::io_error("Could not read the upload")))?
            .map_err(|e| ChunkError::Other(HallError::io(e)))?;
        if len != u.size.max(0) as u64 || (!u.sha256.is_empty() && u.sha256 != sha) {
            // Not what the page said it was sending: start the file over.
            let _ = std::fs::remove_file(&part);
            return Err(ChunkError::Other(invalid("sha256 不一致，请重新上传这个文件")));
        }
        std::fs::rename(&part, &u.path).map_err(|e| ChunkError::Other(HallError::io(e)))?;
        self.db
            .execute(sql(
                "UPDATE hall_upload SET status='complete',sha256=?,updated_at=? WHERE upload_id=?",
                vec![sha.into(), now().into(), id.into()],
            ))
            .await
            .map_err(|e| ChunkError::Other(storage(e)))?;
        Ok(self.view(self.row(id).await.map_err(ChunkError::Other)?.ok_or(ChunkError::NotFound)?))
    }

    pub async fn cancel(&self, id: &str) -> Result<bool, HallError> {
        let n = self
            .db
            .execute(sql("UPDATE hall_upload SET status='cancelled',updated_at=? WHERE upload_id=? AND status='open'", vec![now().into(), id.into()]))
            .await
            .map_err(storage)?
            .rows_affected();
        if n == 1 {
            let _ = std::fs::remove_dir_all(self.root.join(id));
        }
        Ok(n == 1)
    }

    /// A finished upload as a file to send or attach.
    pub async fn resolve(&self, id: &str) -> Result<Source, HallError> {
        let u = self.row(id).await?.ok_or_else(|| HallError::not_found("No such upload"))?;
        if u.status != "complete" {
            return Err(invalid("A file has not finished uploading"));
        }
        Ok(Source { name: u.name, path: PathBuf::from(u.path), size: u.size.max(0) as u64, sha256: u.sha256 })
    }

    /// Drops uploads nobody touched for the limit's `partial_ttl` (finished
    /// ones: seven times as long).
    pub async fn gc(&self) {
        let ttl = self.limits.partial_ttl.as_secs() as i64;
        let open_before = (Utc::now() - ChronoDuration::seconds(ttl)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let done_before = (Utc::now() - ChronoDuration::seconds(ttl * 7)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let old = Upload::find_by_statement(sql(
            &format!("SELECT {COLS} FROM hall_upload WHERE status!='cancelled' AND ((status='open' AND updated_at<?) OR (status='complete' AND updated_at<?))"),
            vec![open_before.into(), done_before.into()],
        ))
        .all(&self.db)
        .await
        .unwrap_or_default();
        for u in old {
            let _ = std::fs::remove_dir_all(self.root.join(&u.upload_id));
            let _ = self
                .db
                .execute(sql("UPDATE hall_upload SET status='cancelled',updated_at=? WHERE upload_id=?", vec![now().into(), u.upload_id.into()]))
                .await;
        }
    }
}
