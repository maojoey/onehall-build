//! The byte endpoints of files, streamed to and from disk (never held whole):
//!
//! * `PUT /files/upload/{id}?offset=N`: the next piece of a browser upload;
//!   `N` must be what the hall already holds. Answers `{offset}`; a wrong `N`
//!   is `409` with the right one, so a page that lost its place just asks.
//! * `GET /files/upload/{id}`: how much of an upload the hall holds.
//! * `GET /files/download/{xferId}`: a file this hall holds, with `Range`
//!   and an `ETag` of its sha256.
//!
//! All of it is the owner's (bearer token); the headquarters reaches a
//! branch's copy through the gateway's streaming frames.
use axum::{
    body::Body,
    extract::{Path, Query, Request},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, put},
    Extension, Json, Router,
};
use futures_util::StreamExt;
use onehall_core::{
    cross::uploads::ChunkError,
    error::HallError,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::cross_api::Cross;

pub fn chunk_error(e: ChunkError) -> HallError {
    match e {
        ChunkError::NotFound => HallError::not_found("No such upload"),
        ChunkError::Closed => HallError::invalid_input("The upload is not open any more"),
        ChunkError::Offset(n) => HallError::invalid_input(format!("The hall holds {n} bytes of this file")),
        ChunkError::Other(e) => e,
    }
}

pub fn routes(cross: Arc<Cross>, owner_token: String) -> Router {
    let token: Arc<str> = owner_token.into();
    Router::new()
        .route("/files/upload/{id}", put(put_chunk).get(upload_status))
        .route("/files/download/{id}", get(download))
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let token = token.clone();
            async move { onehall_core::api::require_bearer(req, next, &token).await }
        }))
        .layer(Extension(cross))
}

fn json_status(status: StatusCode, v: serde_json::Value) -> Response {
    (status, Json(v)).into_response()
}

fn busy() -> &'static Mutex<HashSet<String>> {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}
/// One writer per upload at a time.
struct Writing(String);
impl Writing {
    fn take(id: &str) -> Option<Writing> {
        busy().lock().unwrap().insert(id.to_owned()).then(|| Writing(id.to_owned()))
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        busy().lock().unwrap().remove(&self.0);
    }
}

#[derive(Deserialize)]
struct Offset {
    offset: u64,
}

async fn upload_status(Extension(c): Extension<Arc<Cross>>, Path(id): Path<String>) -> Response {
    match c.engine.uploads().get(&id).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => json_status(StatusCode::NOT_FOUND, json!({"error": "No such upload"})),
        Err(e) => e.into_response(),
    }
}

async fn put_chunk(Extension(c): Extension<Arc<Cross>>, Path(id): Path<String>, Query(q): Query<Offset>, body: Body) -> Response {
    let uploads = c.engine.uploads();
    let Some(_writing) = Writing::take(&id) else {
        let have = uploads.get(&id).await.ok().flatten().map(|v| v.offset).unwrap_or(0);
        return json_status(StatusCode::CONFLICT, json!({"error": "Another piece is being written", "offset": have}));
    };
    let (file, view) = match uploads.begin_chunk(&id, q.offset).await {
        Ok(x) => x,
        Err(ChunkError::NotFound) => return json_status(StatusCode::NOT_FOUND, json!({"error": "No such upload"})),
        Err(ChunkError::Closed) => return json_status(StatusCode::GONE, json!({"error": "The upload is not open any more"})),
        Err(ChunkError::Offset(n)) => return json_status(StatusCode::CONFLICT, json!({"error": "Wrong offset", "offset": n})),
        Err(ChunkError::Other(e)) => return e.into_response(),
    };
    let room = view.upload.size.max(0) as u64 - view.offset;
    let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut data = body.into_data_stream();
    let mut wrote = 0u64;
    let mut cut = false;
    let mut too_much = false;
    while let Some(piece) = data.next().await {
        let Ok(piece) = piece else {
            // The page went away mid-piece: what arrived is kept.
            cut = true;
            break;
        };
        if wrote + piece.len() as u64 > room {
            too_much = true;
            break;
        }
        if file.write_all(&piece).await.is_err() {
            return json_status(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "The file could not be written"}));
        }
        wrote += piece.len() as u64;
    }
    if file.flush().await.is_err() {
        return json_status(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "The file could not be written"}));
    }
    drop(file);
    let offset = view.offset + wrote;
    if too_much {
        return json_status(StatusCode::PAYLOAD_TOO_LARGE, json!({"error": "More bytes than the file has", "offset": offset}));
    }
    if cut {
        return json_status(StatusCode::BAD_REQUEST, json!({"error": "The piece was cut", "offset": offset}));
    }
    json_status(StatusCode::OK, json!({"offset": offset}))
}

/// `(start, end)` inclusive, or `None` for no usable range; `Err` for one that
/// cannot be satisfied.
fn parse_range(h: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = h.trim().strip_prefix("bytes=") else { return Ok(None) };
    if spec.contains(',') {
        return Ok(None);
    }
    let (a, b) = spec.split_once('-').ok_or(())?;
    if size == 0 {
        return Err(());
    }
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let s: u64 = a.parse().map_err(|_| ())?;
        let e: u64 = if b.is_empty() { size - 1 } else { b.parse().map_err(|_| ())? };
        (s, e.min(size - 1))
    };
    if start > end || start >= size {
        return Err(());
    }
    Ok(Some((start, end)))
}

fn disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", urlencoding::encode(name))
}

async fn download(Extension(c): Extension<Arc<Cross>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let x = match c.engine.xfers().readable(&id).await {
        Ok(Some(x)) => x,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return e.into_response(),
    };
    let mut file = match tokio::fs::File::open(&x.path).await {
        Ok(f) => f,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let size = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let etag = format!("\"{}\"", x.sha256);
    let get = |k: header::HeaderName| headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
    if get(header::IF_NONE_MATCH).is_some_and(|t| t.split(',').any(|t| t.trim() == etag)) {
        return Response::builder().status(StatusCode::NOT_MODIFIED).header(header::ETAG, &etag).body(Body::empty()).unwrap();
    }
    // A range only counts for the version the client saw.
    let range_ok = get(header::IF_RANGE).is_none_or(|t| t == etag);
    let range = match get(header::RANGE).filter(|_| range_ok) {
        Some(h) => match parse_range(&h, size) {
            Ok(r) => r,
            Err(()) => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .body(Body::empty())
                    .unwrap();
            }
        },
        None => None,
    };
    let (start, end, status) = match range {
        Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT),
        None => (0, size.saturating_sub(1), StatusCode::OK),
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = tokio_util::io::ReaderStream::with_capacity(tokio::io::AsyncReadExt::take(file, len), 256 * 1024);
    let mut res = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, len)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &etag)
        .header(header::CONTENT_DISPOSITION, disposition(&x.name))
        .header(header::CACHE_CONTROL, "private, no-cache");
    if status == StatusCode::PARTIAL_CONTENT {
        res = res.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    res.body(Body::from_stream(stream)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cross_api::RunTokens, hub::Hub};
    use async_trait::async_trait;
    use onehall_core::cross::{
        engine::Engine,
        runner::{RunState, Runner},
        store,
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Ok(Some((0, 9))));
        assert_eq!(parse_range("bytes=90-", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=-10", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=50-500", 100), Ok(Some((50, 99))));
        assert_eq!(parse_range("bytes=100-", 100), Err(()));
        assert_eq!(parse_range("bytes=5-2", 100), Err(()));
        assert_eq!(parse_range("items=1-2", 100), Ok(None));
        assert_eq!(parse_range("bytes=0-1,5-6", 100), Ok(None));
    }

    struct Idle;
    #[async_trait]
    impl Runner for Idle {
        async fn head(&self) -> Result<Option<String>, HallError> {
            Ok(None)
        }
        async fn start(&self, _: &str, _: &str, _: &str, _: &str) -> Result<String, HallError> {
            Ok("task-1".into())
        }
        async fn state(&self, _: &str) -> Result<RunState, HallError> {
            Ok(RunState::Running)
        }
        async fn cancel(&self, _: &str) -> Result<(), HallError> {
            Ok(())
        }
        async fn steer(&self, _: &str, _: &str) -> Result<bool, HallError> {
            Ok(false)
        }
    }

    const TOKEN: &str = "owner";

    async fn app() -> (Router, Arc<Cross>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = onehall_store::testing::fresh_in_memory_db().await.conn;
        store::set_identity(&db, "hq", "hq").await.unwrap();
        let hub = Hub::new(db.clone());
        let engine = Engine::new(db.clone(), Arc::new(Idle), hub.clone(), dir.path().to_path_buf());
        let cross = Arc::new(Cross { hub, engine, db, tokens: Arc::new(RunTokens::default()), data_dir: dir.path().to_path_buf(), codeg: None, control: None });
        (routes(cross.clone(), TOKEN.into()), cross, dir)
    }

    async fn call(app: &Router, method: &str, uri: &str, headers: &[(&str, String)], body: Body) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = axum::http::Request::builder().method(method).uri(uri).header("authorization", format!("Bearer {TOKEN}"));
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (parts.status, parts.headers, axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec())
    }

    fn json_of(b: &[u8]) -> serde_json::Value {
        serde_json::from_slice(b).unwrap()
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn an_upload_resumes_from_what_the_hall_holds_and_checks_the_hash() {
        let (app, c, _dir) = app().await;
        let data = pattern(3_000_000);
        let sha = format!("{:x}", Sha256::digest(&data));
        let up = c.engine.uploads().create("big file.bin", data.len() as u64, &sha, "page-1").await.unwrap();
        let id = up.upload.upload_id.clone();
        let put = |off: u64, bytes: Vec<u8>| {
            let (app, id) = (app.clone(), id.clone());
            async move { call(&app, "PUT", &format!("/files/upload/{id}?offset={off}"), &[], Body::from(bytes)).await }
        };
        // No token, no entry.
        let r = app.clone().oneshot(axum::http::Request::builder().method("PUT").uri(format!("/files/upload/{id}?offset=0")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // First piece.
        let (st, _, b) = put(0, data[..1_000_000].to_vec()).await;
        assert_eq!((st, json_of(&b)["offset"].as_u64()), (StatusCode::OK, Some(1_000_000)));
        // A piece that starts in the wrong place is refused and says where to go on.
        let (st, _, b) = put(500_000, data[500_000..800_000].to_vec()).await;
        assert_eq!((st, json_of(&b)["offset"].as_u64()), (StatusCode::CONFLICT, Some(1_000_000)));
        // The connection dies in the middle of the next piece: what came is kept.
        let cut = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(data[1_000_000..1_300_000].to_vec())),
            Err(std::io::Error::other("reset")),
        ]);
        let (st, _, b) = call(&app, "PUT", &format!("/files/upload/{id}?offset=1000000"), &[], Body::from_stream(cut)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&b)["offset"].as_u64(), Some(1_300_000));
        // The page asks and goes on from there.
        let (st, _, b) = call(&app, "GET", &format!("/files/upload/{id}"), &[], Body::empty()).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(json_of(&b)["offset"].as_u64(), Some(1_300_000));
        // Completing early says how far it is.
        assert!(matches!(c.engine.uploads().complete(&id).await, Err(onehall_core::cross::uploads::ChunkError::Offset(1_300_000))));
        // More than the file has is refused.
        let (st, _, _) = put(1_300_000, vec![0u8; 2_000_000]).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        let (st, _, b) = put(1_300_000, data[1_300_000..].to_vec()).await;
        assert_eq!((st, json_of(&b)["offset"].as_u64()), (StatusCode::OK, Some(3_000_000)));
        let done = c.engine.uploads().complete(&id).await.ok().unwrap();
        assert_eq!(done.upload.status, "complete");
        assert_eq!(std::fs::read(&done.upload.path).unwrap(), data);
    }

    #[tokio::test]
    async fn a_wrong_hash_discards_the_upload_so_it_starts_over() {
        let (app, c, _dir) = app().await;
        let data = pattern(100_000);
        let up = c.engine.uploads().create("a.bin", data.len() as u64, &"0".repeat(64), "").await.unwrap();
        let id = up.upload.upload_id;
        let (st, _, _) = call(&app, "PUT", &format!("/files/upload/{id}?offset=0"), &[], Body::from(data)).await;
        assert_eq!(st, StatusCode::OK);
        assert!(c.engine.uploads().complete(&id).await.is_err());
        assert_eq!(c.engine.uploads().get(&id).await.unwrap().unwrap().offset, 0);
    }

    #[tokio::test]
    async fn a_received_file_downloads_with_ranges_and_an_etag() {
        let (app, c, dir) = app().await;
        let data = pattern(1_000_000);
        let sha = format!("{:x}", Sha256::digest(&data));
        let up = c.engine.uploads().create("r.bin", data.len() as u64, &sha, "").await.unwrap();
        let id = up.upload.upload_id;
        call(&app, "PUT", &format!("/files/upload/{id}?offset=0"), &[], Body::from(data.clone())).await;
        let done = c.engine.uploads().complete(&id).await.ok().unwrap();
        // Same-hall copies make a finished receive row (what a task's files are).
        let refs = vec![onehall_core::cross::model::FileRef {
            name: "r.bin".into(),
            path: done.upload.path.clone(),
            size: data.len() as u64,
            sha256: sha.clone(),
            xfer_id: "feedface0001".into(),
        }];
        c.engine.xfers().store_local("hq", "req-1", "result", &refs).await.unwrap();
        let _keep = dir;
        let (st, h, b) = call(&app, "GET", "/files/download/feedface0001", &[], Body::empty()).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(b, data);
        assert_eq!(h[header::ETAG].to_str().unwrap(), format!("\"{sha}\""));
        assert!(h[header::CONTENT_DISPOSITION].to_str().unwrap().contains("r.bin"));
        let (st, h, b) = call(&app, "GET", "/files/download/feedface0001", &[("range", "bytes=999000-".into())], Body::empty()).await;
        assert_eq!(st, StatusCode::PARTIAL_CONTENT);
        assert_eq!(b, data[999_000..]);
        assert_eq!(h[header::CONTENT_RANGE].to_str().unwrap(), "bytes 999000-999999/1000000");
        let (st, _, b) = call(&app, "GET", "/files/download/feedface0001", &[("range", "bytes=-10".into())], Body::empty()).await;
        assert_eq!((st, b), (StatusCode::PARTIAL_CONTENT, data[999_990..].to_vec()));
        let (st, _, _) = call(&app, "GET", "/files/download/feedface0001", &[("range", "bytes=2000000-".into())], Body::empty()).await;
        assert_eq!(st, StatusCode::RANGE_NOT_SATISFIABLE);
        let (st, _, b) = call(&app, "GET", "/files/download/feedface0001", &[("if-none-match", format!("\"{sha}\""))], Body::empty()).await;
        assert_eq!((st, b.len()), (StatusCode::NOT_MODIFIED, 0));
        let (st, _, _) = call(&app, "GET", "/files/download/nope00000001", &[], Body::empty()).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
}
