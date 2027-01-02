//! Unbounded HTTP Range media streaming for paired mobile and web devices
//! (`POST /api/v1/workspace/worktree-file-stream-open`,
//! `GET|HEAD|DELETE /api/v1/workspace/worktree-file-stream/{token}`).
//!
//! Files are authorized through the exact same worktree jail, symlink-hop expansion, `O_NOFOLLOW`,
//! `ensure_opened_inside`, `is_sensitive_path`, and `session_shown_path` boundary as
//! [`super::worktree_file_read`]. Streamable media (`video`, `audio`, `pdf`) has NO 8 MiB ceiling:
//! the server retains the verified descriptor behind a 256-bit random capability token and serves
//! RFC 9110 `Range: bytes=...` (`206 Partial Content`) in fixed 64 KiB positional chunks while
//! checking device revocation on every request.

use crate::paired_host::file_read::content_version;
use crate::remote::worktree_file_read::{
    detect_binary_kind_and_mime, open_in_root_file, open_outside_worktree_shown_file,
    WorktreeFileReadError,
};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use ferryx_foundation::file_preview_text::limits;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Advertised when the gateway supports capability-token HTTP Range media streaming.
pub const WORKTREE_FILE_STREAM_CAPABILITY: &str = "worktreeFileStreamV1";

const STREAM_TTL_MS: u64 = 15 * 60 * 1000;
const MAX_STREAMS_PER_DEVICE: usize = 16;
const MAX_STREAMS_GLOBAL: usize = 128;
const MAX_CONCURRENT_STREAMS: usize = 16;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeFileStreamOpenRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub worktree_id: Option<String>,
    pub path: String,
    #[serde(default)]
    pub registry_id: Option<String>,
}

impl WorktreeFileStreamOpenRequest {
    pub fn root(&self) -> Result<super::worktree_file_read::ReadRoot, WorktreeFileReadError> {
        let req = super::worktree_file_read::WorktreeFileReadRequest {
            session_id: self.session_id.clone(),
            worktree_id: self.worktree_id.clone(),
            path: self.path.clone(),
            line: None,
            include_binary: true,
            offset: None,
            max_bytes: None,
            version: None,
            registry_id: self.registry_id.clone(),
            asset_refs: Vec::new(),
        };
        req.root()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeFileStreamOpened {
    pub stream_token: String,
    pub rel_path: String,
    pub kind: String,
    pub media_type: String,
    pub size: u64,
    pub version: String,
}

pub struct OpenedStreamFile {
    pub file: std::fs::File,
    pub rel_path: String,
    pub kind: &'static str,
    pub media_type: &'static str,
    pub size: u64,
    pub version: String,
}

pub struct StreamRecord {
    pub device_id: String,
    pub file: std::fs::File,
    pub byte_length: u64,
    pub version: String,
    pub media_type: &'static str,
    pub revoked: AtomicBool,
    pub revoked_watch: tokio::sync::watch::Receiver<bool>,
    pub last_access_ms: AtomicU64,
    pub stream_permits: Mutex<Vec<OwnedSemaphorePermit>>,
}

impl StreamRecord {
    pub fn is_revoked(&self) -> bool {
        if self.revoked.load(Ordering::SeqCst) {
            return true;
        }
        if *self.revoked_watch.borrow() {
            self.mark_revoked();
            return true;
        }
        false
    }

    pub fn mark_revoked(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        self.stream_permits.lock().clear();
    }
}

struct ParkedStreamPermit {
    record: Arc<StreamRecord>,
}

impl ParkedStreamPermit {
    fn park(record: &Arc<StreamRecord>, permit: OwnedSemaphorePermit) -> Self {
        record.stream_permits.lock().push(permit);
        Self {
            record: Arc::clone(record),
        }
    }
}

impl Drop for ParkedStreamPermit {
    fn drop(&mut self) {
        let _ = self.record.stream_permits.lock().pop();
    }
}

pub struct WorktreeFileStreamRegistry {
    handles: Mutex<HashMap<String, Arc<StreamRecord>>>,
    gate: Arc<Semaphore>,
    started_at: std::time::Instant,
}

impl Default for WorktreeFileStreamRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WorktreeFileStreamRegistry {
    pub fn new() -> Self {
        Self {
            handles: Mutex::new(HashMap::new()),
            gate: Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS)),
            started_at: std::time::Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn sweep_locked(handles: &mut HashMap<String, Arc<StreamRecord>>, now_ms: u64) {
        handles.retain(|_, record| {
            let alive = !record.is_revoked()
                && now_ms.saturating_sub(record.last_access_ms.load(Ordering::Relaxed))
                    <= STREAM_TTL_MS;
            if !alive {
                record.mark_revoked();
            }
            alive
        });
    }

    pub fn register(
        &self,
        device_id: String,
        opened: OpenedStreamFile,
        revoked_watch: tokio::sync::watch::Receiver<bool>,
    ) -> Option<WorktreeFileStreamOpened> {
        let now_ms = self.now_ms();
        let token = new_stream_token();
        let response = WorktreeFileStreamOpened {
            stream_token: token.clone(),
            rel_path: opened.rel_path,
            kind: opened.kind.to_string(),
            media_type: opened.media_type.to_string(),
            size: opened.size,
            version: opened.version.clone(),
        };
        let record = Arc::new(StreamRecord {
            device_id: device_id.clone(),
            file: opened.file,
            byte_length: opened.size,
            version: opened.version,
            media_type: opened.media_type,
            revoked: AtomicBool::new(false),
            revoked_watch,
            last_access_ms: AtomicU64::new(now_ms),
            stream_permits: Mutex::new(Vec::new()),
        });
        let mut handles = self.handles.lock();
        if record.is_revoked() {
            return None;
        }
        Self::sweep_locked(&mut handles, now_ms);

        // Enforce per-device handle budget by evicting oldest handle for this device.
        let mut device_tokens: Vec<(String, u64)> = handles
            .iter()
            .filter(|(_, rec)| rec.device_id == device_id)
            .map(|(k, rec)| (k.clone(), rec.last_access_ms.load(Ordering::Relaxed)))
            .collect();
        if device_tokens.len() >= MAX_STREAMS_PER_DEVICE {
            device_tokens.sort_by_key(|(_, ts)| *ts);
            let evict_count = device_tokens.len() + 1 - MAX_STREAMS_PER_DEVICE;
            for (old_key, _) in device_tokens.into_iter().take(evict_count) {
                if let Some(old) = handles.remove(&old_key) {
                    old.mark_revoked();
                }
            }
        }
        // Enforce global cap by evicting oldest handle overall.
        if handles.len() >= MAX_STREAMS_GLOBAL {
            if let Some(oldest_key) = handles
                .iter()
                .min_by_key(|(_, rec)| rec.last_access_ms.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            {
                if let Some(old) = handles.remove(&oldest_key) {
                    old.mark_revoked();
                }
            }
        }

        handles.insert(token, record);
        Some(response)
    }

    pub fn lookup(&self, token: &str) -> Option<Arc<StreamRecord>> {
        let now_ms = self.now_ms();
        let mut handles = self.handles.lock();
        let record = handles.get(token)?.clone();
        if record.is_revoked()
            || now_ms.saturating_sub(record.last_access_ms.load(Ordering::Relaxed)) > STREAM_TTL_MS
        {
            record.mark_revoked();
            handles.remove(token);
            return None;
        }
        record.last_access_ms.store(now_ms, Ordering::Relaxed);
        Some(record)
    }

    pub fn revoke(&self, token: &str) -> bool {
        if let Some(record) = self.handles.lock().remove(token) {
            record.mark_revoked();
            true
        } else {
            false
        }
    }

    /// Revokes `token` only if owned by `caller_device_id` or `caller_is_control` is true.
    pub fn revoke_if_authorized(
        &self,
        token: &str,
        caller_device_id: &str,
        caller_is_control: bool,
    ) -> bool {
        let mut handles = self.handles.lock();
        let allowed = handles
            .get(token)
            .is_some_and(|rec| caller_is_control || rec.device_id == caller_device_id);
        if !allowed {
            return false;
        }
        if let Some(record) = handles.remove(token) {
            record.mark_revoked();
            true
        } else {
            false
        }
    }

    pub fn revoke_device(&self, device_id: &str) {
        let mut handles = self.handles.lock();
        handles.retain(|_, record| {
            if record.device_id == device_id {
                record.mark_revoked();
                false
            } else {
                true
            }
        });
    }

    pub fn try_acquire_stream(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.gate).try_acquire_owned().ok()
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.now_ms()
    }
}

fn new_stream_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn classify_streamable_file(
    file: std::fs::File,
    canonical: &Path,
    rel_path: String,
) -> Result<OpenedStreamFile, WorktreeFileReadError> {
    let meta = file
        .metadata()
        .map_err(|_| WorktreeFileReadError::NotFound)?;
    if !meta.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    let Some((kind, media_type)) = detect_binary_kind_and_mime(canonical) else {
        return Err(WorktreeFileReadError::Binary);
    };
    // Stream endpoint serves video, audio, and PDF only (never inline SVG/HTML/images;
    // images continue through `worktree-file-read` with its 32 MiB cap).
    if !matches!(kind, "video" | "audio" | "pdf") {
        return Err(WorktreeFileReadError::Binary);
    }
    let size = meta.len();
    let version = content_version(&meta);
    Ok(OpenedStreamFile {
        file,
        rel_path,
        kind,
        media_type,
        size,
        version,
    })
}

/// Opens a streamable media file strictly inside `root` (blocking).
pub fn open_stream_in_root(
    root: &Path,
    aliases: &[PathBuf],
    relative_base: Option<&Path>,
    input: &str,
) -> Result<OpenedStreamFile, WorktreeFileReadError> {
    let (file, canonical, rel_path) = open_in_root_file(root, aliases, relative_base, input)?;
    classify_streamable_file(file, &canonical, rel_path)
}

/// Opens a streamable media file outside the worktree after `session_shown_path` verification (blocking).
pub fn open_stream_outside_worktree_shown(
    path: &Path,
) -> Result<OpenedStreamFile, WorktreeFileReadError> {
    let (file, canonical, rel_path) = open_outside_worktree_shown_file(path)?;
    classify_streamable_file(file, &canonical, rel_path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeOutcome {
    Satisfiable { start: u64, end: u64 },
    Unsatisfiable,
    Ignored,
}

/// RFC 9110 single-range parser (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`),
/// matching range unit case-insensitively per RFC 9110 §14.1.
pub fn parse_range_header(raw: &str, len: u64) -> RangeOutcome {
    let trimmed = raw.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return RangeOutcome::Ignored;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return RangeOutcome::Ignored;
    }
    if spec.contains(',') {
        return RangeOutcome::Ignored;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeOutcome::Ignored;
    };
    let (first, last) = (first.trim(), last.trim());
    let parse = |v: &str| v.parse::<u64>().ok();
    let (start, end) = match (first.is_empty(), last.is_empty()) {
        (true, false) => {
            let Some(suffix) = parse(last) else {
                return RangeOutcome::Ignored;
            };
            if suffix == 0 || len == 0 {
                return RangeOutcome::Unsatisfiable;
            }
            (len.saturating_sub(suffix), len - 1)
        }
        (false, true) => {
            let Some(start) = parse(first) else {
                return RangeOutcome::Ignored;
            };
            if start >= len {
                return RangeOutcome::Unsatisfiable;
            }
            (start, len - 1)
        }
        (false, false) => {
            let (Some(start), Some(end)) = (parse(first), parse(last)) else {
                return RangeOutcome::Ignored;
            };
            if start > end {
                return RangeOutcome::Ignored;
            }
            if start >= len {
                return RangeOutcome::Unsatisfiable;
            }
            (start, end.min(len - 1))
        }
        (true, true) => return RangeOutcome::Ignored,
    };
    RangeOutcome::Satisfiable { start, end }
}

fn read_at(file: &std::fs::File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buffer, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buffer, offset);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "positional reads are unavailable on this platform",
        ))
    }
}

fn read_chunk(file: &std::fs::File, offset: u64, want: usize) -> std::io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        match read_at(file, &mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

fn base_headers(media_type: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(media_type)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers
}

fn status_only(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

/// Streams a `GET`/`HEAD` HTTP Range response from an authorized [`StreamRecord`].
pub async fn serve_stream_response(
    method: Method,
    headers: &HeaderMap,
    record: Arc<StreamRecord>,
    permit: OwnedSemaphorePermit,
    registry: Arc<WorktreeFileStreamRegistry>,
) -> Response {
    let probe = record.file.try_clone();
    let current = match probe {
        Ok(clone) => {
            match ferryx_foundation::blocking::run_blocking(move || {
                clone
                    .metadata()
                    .map(|m| (m.len(), content_version(&m)))
                    .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
            })
            .await
            {
                Ok(meta) => meta,
                Err(_) => return status_only(StatusCode::CONFLICT),
            }
        }
        Err(_) => return status_only(StatusCode::CONFLICT),
    };
    if current.0 != record.byte_length || current.1 != record.version {
        return status_only(StatusCode::CONFLICT);
    }

    let length = record.byte_length;
    let media_type = record.media_type;
    let range = if method == Method::HEAD {
        None
    } else {
        headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(|raw| parse_range_header(raw, length))
    };

    let (status, start, end) = match range {
        Some(RangeOutcome::Unsatisfiable) => {
            let mut resp = status_only(StatusCode::RANGE_NOT_SATISFIABLE);
            resp.headers_mut().extend(base_headers(media_type));
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{length}"))
                    .unwrap_or(HeaderValue::from_static("bytes */0")),
            );
            return resp;
        }
        Some(RangeOutcome::Satisfiable { start, end }) => (StatusCode::PARTIAL_CONTENT, start, end),
        _ => (StatusCode::OK, 0, length.saturating_sub(1)),
    };
    let body_length = if length == 0 { 0 } else { end - start + 1 };

    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    resp.headers_mut().extend(base_headers(media_type));
    resp.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&body_length.to_string()).unwrap_or(HeaderValue::from_static("0")),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{length}"))
                .unwrap_or(HeaderValue::from_static("bytes */0")),
        );
    }
    if method == Method::HEAD || body_length == 0 {
        return resp;
    }

    let Ok(clone) = record.file.try_clone() else {
        return status_only(StatusCode::CONFLICT);
    };

    struct StreamState {
        file: Arc<std::fs::File>,
        record: Arc<StreamRecord>,
        registry: Arc<WorktreeFileStreamRegistry>,
        offset: u64,
        remaining: u64,
        _permit: Option<ParkedStreamPermit>,
    }

    let parked = ParkedStreamPermit::park(&record, permit);
    let body = futures_util::stream::unfold(
        StreamState {
            file: Arc::new(clone),
            record,
            registry,
            offset: start,
            remaining: body_length,
            _permit: Some(parked),
        },
        |mut st| async move {
            if st.remaining == 0 {
                return None;
            }
            if st.record.is_revoked() {
                st._permit.take();
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "media stream revoked",
                    )),
                    st,
                ));
            }
            // Refresh idle timestamp on every chunk so >15 min continuous playback never expires.
            st.record
                .last_access_ms
                .store(st.registry.elapsed_ms(), Ordering::Relaxed);
            let want = st.remaining.min(limits::STREAM_CHUNK_BYTES as u64) as usize;
            let file = Arc::clone(&st.file);
            let offset = st.offset;
            let chunk =
                ferryx_foundation::task::spawn_blocking(move || read_chunk(&file, offset, want))
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
            match chunk {
                Ok(buf) if buf.is_empty() => {
                    st._permit.take();
                    Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "streamed file shrank on disk",
                        )),
                        st,
                    ))
                }
                Ok(buf) => {
                    st.offset += buf.len() as u64;
                    st.remaining -= buf.len() as u64;
                    Some((Ok(Bytes::from(buf)), st))
                }
                Err(err) => {
                    st._permit.take();
                    Some((Err(err), st))
                }
            }
        },
    );
    *resp.body_mut() = Body::from_stream(body);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_range_header_supports_closed_open_suffix_and_rejects_past_eof() {
        assert_eq!(
            parse_range_header("bytes=0-99", 1000),
            RangeOutcome::Satisfiable { start: 0, end: 99 }
        );
        assert_eq!(
            parse_range_header("bytes=500-", 1000),
            RangeOutcome::Satisfiable {
                start: 500,
                end: 999
            }
        );
        assert_eq!(
            parse_range_header("bytes=-128", 1000),
            RangeOutcome::Satisfiable {
                start: 872,
                end: 999
            }
        );
        assert_eq!(
            parse_range_header("bytes=1000-1200", 1000),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=0-1,2-3", 1000),
            RangeOutcome::Ignored
        );
    }

    #[test]
    fn open_stream_allows_large_video_beyond_8_mib_and_rejects_svg() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        let f = std::fs::File::create(&video).unwrap();
        let big = 20 * 1024 * 1024u64;
        f.set_len(big).unwrap();
        let opened = open_stream_in_root(dir.path(), &[], None, "demo.mp4").unwrap();
        assert_eq!(opened.kind, "video");
        assert_eq!(opened.media_type, "video/mp4");
        assert_eq!(opened.size, big);

        // SVG must not be served via the inline media stream endpoint.
        let svg = dir.path().join("xss.svg");
        std::fs::write(&svg, b"<svg><script>alert(1)</script></svg>").unwrap();
        assert!(matches!(
            open_stream_in_root(dir.path(), &[], None, "xss.svg"),
            Err(WorktreeFileReadError::Binary)
        ));
    }

    #[test]
    fn parse_range_header_is_case_insensitive_for_unit() {
        assert_eq!(
            parse_range_header("BYTES=10-20", 100),
            RangeOutcome::Satisfiable { start: 10, end: 20 }
        );
    }

    #[test]
    fn permission_downgrade_watch_and_owner_scoped_delete_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.mp4");
        std::fs::write(&video, b"0123456789").unwrap();
        let opened = open_stream_in_root(dir.path(), &[], None, "clip.mp4").unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let reg = WorktreeFileStreamRegistry::new();
        let resp = reg.register("dev-owner".into(), opened, rx).unwrap();

        // A different non-Control device cannot DELETE the owner's stream.
        assert!(!reg.revoke_if_authorized(&resp.stream_token, "dev-other", false));
        assert!(reg.lookup(&resp.stream_token).is_some());

        // Signaling the open-time watch (e.g. Control -> View downgrade) immediately revokes it.
        tx.send_replace(true);
        assert!(reg.lookup(&resp.stream_token).is_none());
    }
}
