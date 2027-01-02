//! Bounded, crash-safe, cross-platform on-disk terminal scrollback tail store.
//!
//! Stores redacted, compressed visual scrollback tails under `<data>/pane-scrollback/<session_id>.bin`
//! so reopened shells and resumed agent panes restore prior visual history after a host reboot or
//! daemon crash.
//!
//! Security & durability invariants:
//! - Session IDs are strictly validated to prevent path traversal and reserved OS filenames.
//! - Sensitive credentials (Bearer tokens, API keys, `KEYFERRYX_SESSION_TOKEN`, env/JSON secrets,
//!   URL credentials, PEM private key blocks) are redacted BEFORE compression and disk write.
//! - Writes are atomic (per-write temp file -> flush/sync -> owner-only permissions -> rename ->
//!   parent dir sync on Unix), enforcing `0o600` files and `0o700` directory on Unix and owner-only
//!   ACLs via `ferryx_foundation::private_file` on Windows.
//! - Async methods (`save`, `load`, `delete`) always offload disk I/O via
//!   `ferryx_foundation::blocking::run_blocking`.
//! - Binary framing includes magic header, format version, codec, flags (`truncated`), UTC
//!   timestamp, uncompressed/compressed lengths, and IEEE CRC32 so corrupt, truncated, or
//!   future-version files fail closed without crashing recovery.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use thiserror::Error;

use crate::output_hub::retained_history::{incomplete_utf8_head, strip_replay_queries};

/// Subdirectory under `<data>` that holds persisted pane scrollback snapshots.
pub const SCROLLBACK_DIR_NAME: &str = "pane-scrollback";
/// Default maximum uncompressed tail bytes stored per session (256 KiB).
pub const DEFAULT_MAX_SESSION_BYTES: usize = 256 * 1024;
/// Default global on-disk byte budget across all stored sessions (64 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Hard ceiling accepted when decoding a file's declared uncompressed size (4 MiB) so a corrupt
/// or tampered file cannot provoke an unbounded allocation.
const HARD_MAX_DECODE_BYTES: usize = 4 * 1024 * 1024;

const FILE_MAGIC: [u8; 4] = *b"FXSB";
const FORMAT_VERSION: u16 = 1;
const HEADER_LEN: usize = 28;
const CODEC_RAW: u8 = 0;
const CODEC_LZ4_BLOCK: u8 = 1;
const FLAG_TRUNCATED: u8 = 0x01;
const MAX_SESSION_ID_LEN: usize = 128;

pub const REDACTED_MARKER: &str = "[REDACTED]";
pub const REDACTED_PRIVATE_KEY_MARKER: &str = "[REDACTED PRIVATE KEY]";

#[derive(Debug, Error)]
pub enum ScrollbackStoreError {
    #[error("invalid session id for scrollback storage: {0}")]
    InvalidSessionId(String),
    #[error("corrupt scrollback snapshot: {0}")]
    CorruptFile(String),
    #[error("unsupported scrollback snapshot version: {0}")]
    UnsupportedVersion(u16),
    #[error("scrollback store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("scrollback blocking task failed: {0}")]
    Blocking(String),
}

/// Decoded on-disk scrollback snapshot ready for preload into `TerminalOutputHub`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollbackSnapshot {
    pub bytes: Vec<u8>,
    pub saved_at_unix_ms: u64,
    /// Part of the session's history is not in `bytes`: the tail was cut to the size cap, or
    /// output had already been lost when it was saved. A restore reports it as a gap.
    pub truncated: bool,
}

/// Bounded, crash-safe on-disk store for compressed, redacted terminal scrollback tails.
#[derive(Clone)]
pub struct ScrollbackDiskStore {
    root: PathBuf,
    max_session_bytes: usize,
    max_total_bytes: u64,
    /// Serializes writes and LRU sweeps within this store instance so eviction never races a
    /// concurrent atomic rename.
    io_lock: Arc<Mutex<()>>,
    /// Monotonic in-process recency stamp used as a tie-breaker on coarse-mtime filesystems.
    touch_seq: Arc<AtomicU64>,
    touch_order: Arc<Mutex<HashMap<String, u64>>>,
}

impl std::fmt::Debug for ScrollbackDiskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrollbackDiskStore")
            .field("root", &self.root)
            .field("max_session_bytes", &self.max_session_bytes)
            .field("max_total_bytes", &self.max_total_bytes)
            .finish()
    }
}

impl ScrollbackDiskStore {
    /// Opens a store at `root` with the default caps (256 KiB per session, 64 MiB total LRU).
    pub fn new(root: PathBuf) -> Self {
        Self::with_limits(root, DEFAULT_MAX_SESSION_BYTES, DEFAULT_MAX_TOTAL_BYTES)
    }

    /// Opens a store at `<data_dir>/pane-scrollback` with the default caps.
    pub fn under_data_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join(SCROLLBACK_DIR_NAME))
    }

    /// Opens a store with explicit per-session uncompressed and global on-disk byte caps.
    pub fn with_limits(root: PathBuf, max_session_bytes: usize, max_total_bytes: u64) -> Self {
        Self {
            root,
            max_session_bytes: max_session_bytes.clamp(1, HARD_MAX_DECODE_BYTES),
            max_total_bytes,
            io_lock: Arc::new(Mutex::new(())),
            touch_seq: Arc::new(AtomicU64::new(1)),
            touch_order: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_session_bytes(&self) -> usize {
        self.max_session_bytes
    }

    pub fn max_total_bytes(&self) -> u64 {
        self.max_total_bytes
    }

    /// Resolves `<root>/<sanitized_session_id>.bin`, rejecting path traversal and invalid IDs.
    pub fn snapshot_path(&self, session_id: &str) -> Result<PathBuf, ScrollbackStoreError> {
        let safe = sanitize_session_id(session_id)?;
        let path = self.root.join(format!("{safe}.bin"));
        if path.parent() != Some(self.root.as_path()) {
            return Err(ScrollbackStoreError::InvalidSessionId(
                "resolved path escaped scrollback root".into(),
            ));
        }
        Ok(path)
    }

    /// Redacts, truncates, compresses, and atomically writes `raw_bytes` off the async runtime
    /// via `run_blocking`, then enforces the global LRU byte budget.
    pub async fn save(
        &self,
        session_id: String,
        raw_bytes: Vec<u8>,
    ) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
        let store = self.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(store.save_blocking(&session_id, &raw_bytes))
        })
        .await
        .map_err(|err| ScrollbackStoreError::Blocking(err.message))?
    }

    /// [`Self::save`] for a history that is already missing output, so that the snapshot is
    /// marked partial even when it fits the cap.
    pub async fn save_partial(
        &self,
        session_id: String,
        raw_bytes: Vec<u8>,
    ) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
        let store = self.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(store.write_blocking(&session_id, &raw_bytes, current_unix_ms(), true))
        })
        .await
        .map_err(|err| ScrollbackStoreError::Blocking(err.message))?
    }

    /// Loads and verifies the saved snapshot for `session_id` via `run_blocking`.
    /// Returns `Ok(None)` when no snapshot exists; corrupt or future-version files return `Err`.
    pub async fn load(
        &self,
        session_id: String,
    ) -> Result<Option<ScrollbackSnapshot>, ScrollbackStoreError> {
        let store = self.clone();
        ferryx_foundation::blocking::run_blocking(move || Ok(store.load_blocking(&session_id)))
            .await
            .map_err(|err| ScrollbackStoreError::Blocking(err.message))?
    }

    /// Loads a snapshot for recovery, failing closed on any corrupt, future-version, or I/O error
    /// (logging a warning and returning `None` so recovery never crashes).
    pub async fn load_for_recovery(&self, session_id: String) -> Option<ScrollbackSnapshot> {
        match self.load(session_id.clone()).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    %error,
                    "Ignoring unusable persisted scrollback snapshot during recovery"
                );
                None
            }
        }
    }

    /// Deletes the snapshot for `session_id` (if present) via `run_blocking`.
    pub async fn delete(&self, session_id: String) -> Result<bool, ScrollbackStoreError> {
        let store = self.clone();
        ferryx_foundation::blocking::run_blocking(move || Ok(store.delete_blocking(&session_id)))
            .await
            .map_err(|err| ScrollbackStoreError::Blocking(err.message))?
    }

    /// Synchronous implementation of [`Self::save`]. Never call directly on an async executor.
    pub fn save_blocking(
        &self,
        session_id: &str,
        raw_bytes: &[u8],
    ) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
        self.save_blocking_at(session_id, raw_bytes, current_unix_ms())
    }

    /// Synchronous save with an explicit UTC timestamp (used by deterministic tests).
    pub fn save_blocking_at(
        &self,
        session_id: &str,
        raw_bytes: &[u8],
        saved_at_unix_ms: u64,
    ) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
        self.write_blocking(session_id, raw_bytes, saved_at_unix_ms, false)
    }

    fn write_blocking(
        &self,
        session_id: &str,
        raw_bytes: &[u8],
        saved_at_unix_ms: u64,
        missing_output: bool,
    ) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
        let safe = sanitize_session_id(session_id)?;
        let path = self.snapshot_path(&safe)?;

        // Redact sensitive credentials BEFORE slicing the tail so a PEM block or token that
        // began before the tail boundary is still scrubbed cleanly.
        let mut prepared = redact_scrollback_bytes(raw_bytes);
        strip_replay_queries(&mut prepared);

        let (tail, truncated) = if prepared.len() > self.max_session_bytes {
            let mut slice = &prepared[prepared.len() - self.max_session_bytes..];
            let skip = incomplete_utf8_head(slice);
            if skip < slice.len() {
                slice = &slice[skip..];
            }
            (slice.to_vec(), true)
        } else {
            (prepared, missing_output)
        };

        let encoded = encode_snapshot(&tail, saved_at_unix_ms, truncated)?;

        let _guard = self.io_lock.lock();
        ensure_private_dir(&self.root)?;
        write_atomic_private(&path, &encoded)?;
        self.note_touch(&safe);
        self.evict_lru_locked(Some(&safe))?;

        Ok(ScrollbackSnapshot {
            bytes: tail,
            saved_at_unix_ms,
            truncated,
        })
    }

    /// Synchronous implementation of [`Self::load`]. Never call directly on an async executor.
    pub fn load_blocking(
        &self,
        session_id: &str,
    ) -> Result<Option<ScrollbackSnapshot>, ScrollbackStoreError> {
        let safe = sanitize_session_id(session_id)?;
        let path = self.snapshot_path(&safe)?;
        let raw = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(ScrollbackStoreError::Io(err)),
        };
        let max_decode = self
            .max_session_bytes
            .max(DEFAULT_MAX_SESSION_BYTES)
            .min(HARD_MAX_DECODE_BYTES);
        let snapshot = decode_snapshot(&raw, max_decode)?;
        // Refresh recency for LRU ordering on read (best-effort so read-only filesystems still
        // recover scrollback cleanly).
        self.note_touch(&safe);
        if let Ok(file) = fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Ok(Some(snapshot))
    }

    /// Synchronous implementation of [`Self::delete`]. Never call directly on an async executor.
    pub fn delete_blocking(&self, session_id: &str) -> Result<bool, ScrollbackStoreError> {
        let safe = sanitize_session_id(session_id)?;
        let path = self.snapshot_path(&safe)?;
        let _guard = self.io_lock.lock();
        self.touch_order.lock().remove(&safe);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(ScrollbackStoreError::Io(err)),
        }
    }

    fn note_touch(&self, safe_id: &str) {
        let seq = self.touch_seq.fetch_add(1, Ordering::Relaxed);
        self.touch_order.lock().insert(safe_id.to_string(), seq);
    }

    fn evict_lru_locked(&self, protected_id: Option<&str>) -> Result<(), ScrollbackStoreError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(ScrollbackStoreError::Io(err)),
        };

        struct DiskEntry {
            id: String,
            path: PathBuf,
            size: u64,
            mtime_nanos: u128,
            touch_seq: u64,
        }

        let touches = self.touch_order.lock().clone();
        let mut files: Vec<DiskEntry> = Vec::new();
        let mut total_bytes: u64 = 0;

        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Ignore in-flight atomic staging files (`.<id>.tmp.<pid>.<uuid>`).
            if file_name.starts_with('.') {
                continue;
            }
            let Some(id) = file_name.strip_suffix(".bin") else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let touch_seq = touches.get(id).copied().unwrap_or(0);
            total_bytes = total_bytes.saturating_add(size);
            files.push(DiskEntry {
                id: id.to_string(),
                path,
                size,
                mtime_nanos,
                touch_seq,
            });
        }

        if total_bytes <= self.max_total_bytes {
            return Ok(());
        }

        // Oldest first: files untouched in this process (from an earlier boot) sort by mtime
        // ahead of files touched in this process, which sort by strictly monotonic `touch_seq`
        // so coarse-mtime filesystems never scramble in-process LRU recency.
        fn sort_key(entry: &DiskEntry) -> (bool, u128, &str) {
            let touched = entry.touch_seq > 0;
            let stamp = if touched {
                u128::from(entry.touch_seq)
            } else {
                entry.mtime_nanos
            };
            (touched, stamp, entry.id.as_str())
        }
        files.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));

        let mut touch_map = self.touch_order.lock();
        for item in files {
            if total_bytes <= self.max_total_bytes {
                break;
            }
            if protected_id.is_some_and(|protected| protected == item.id) {
                continue;
            }
            match fs::remove_file(&item.path) {
                Ok(()) => {
                    total_bytes = total_bytes.saturating_sub(item.size);
                    touch_map.remove(&item.id);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    total_bytes = total_bytes.saturating_sub(item.size);
                    touch_map.remove(&item.id);
                }
                Err(err) => {
                    tracing::warn!(path = %item.path.display(), %err, "Failed to evict scrollback snapshot");
                }
            }
        }
        Ok(())
    }
}

/// Strictly validates a session ID so it is safe as a single filename stem on macOS, Linux, and
/// Windows. Rejects empty strings, path separators, `..`, leading dots/hyphens, control bytes,
/// drive prefixes, and Windows reserved device names.
pub fn sanitize_session_id(session_id: &str) -> Result<String, ScrollbackStoreError> {
    if session_id.is_empty() || session_id.len() > MAX_SESSION_ID_LEN {
        return Err(ScrollbackStoreError::InvalidSessionId(
            "session id must be 1..=128 ASCII bytes".into(),
        ));
    }
    if session_id.contains("..")
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains('\0')
        || session_id.starts_with('.')
        || session_id.starts_with('-')
    {
        return Err(ScrollbackStoreError::InvalidSessionId(format!(
            "rejected unsafe session id: {session_id:?}"
        )));
    }
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ScrollbackStoreError::InvalidSessionId(format!(
            "session id contains disallowed characters: {session_id:?}"
        )));
    }
    let upper = session_id.to_ascii_uppercase();
    if is_windows_reserved_device(&upper) {
        return Err(ScrollbackStoreError::InvalidSessionId(format!(
            "session id matches reserved OS device name: {session_id:?}"
        )));
    }
    Ok(session_id.to_string())
}

fn is_windows_reserved_device(upper: &str) -> bool {
    matches!(
        upper,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Formats a UTC millisecond timestamp as `YYYY-MM-DD HH:MM:SS UTC` using civil-calendar math.
pub fn format_utc_timestamp(unix_ms: u64) -> String {
    let total_secs = unix_ms / 1000;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let days = (total_secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> `(year, month, day)`).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Clean dim ANSI separator inserted after restored scrollback and before fresh process output.
pub fn format_restored_separator(saved_at_unix_ms: u64) -> String {
    let timestamp = format_utc_timestamp(saved_at_unix_ms);
    format!("\r\n\x1b[2m─── Session restored after restart ({timestamp}) ───\x1b[0m\r\n")
}

// ---------------------------------------------------------------------------
// Atomic private filesystem helpers (cross-platform Unix + Windows)
// ---------------------------------------------------------------------------

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.is_dir();
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = existed;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        if !existed {
            ferryx_foundation::private_file::private_file(dir).map_err(std::io::Error::other)?;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = existed;
    }
    Ok(())
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("scrollback");
    let temp = parent.join(format!(
        ".{stem}.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        {
            let mut file = options.open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(windows)]
        {
            ferryx_foundation::private_file::private_file(&temp).map_err(std::io::Error::other)?;
        }
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_res
}

// ---------------------------------------------------------------------------
// Binary framing (FXSB v1 + LZ4 block + IEEE CRC32)
// ---------------------------------------------------------------------------

fn encode_snapshot(
    uncompressed: &[u8],
    saved_at_unix_ms: u64,
    truncated: bool,
) -> Result<Vec<u8>, ScrollbackStoreError> {
    let uncompressed_len = u32::try_from(uncompressed.len())
        .map_err(|_| ScrollbackStoreError::CorruptFile("snapshot exceeds u32 length".into()))?;
    let lz4 = lz4_compress_block(uncompressed);
    let (codec, payload): (u8, &[u8]) =
        if !uncompressed.is_empty() && lz4.len() < uncompressed.len() {
            (CODEC_LZ4_BLOCK, &lz4)
        } else {
            (CODEC_RAW, uncompressed)
        };
    let compressed_len = u32::try_from(payload.len())
        .map_err(|_| ScrollbackStoreError::CorruptFile("compressed payload exceeds u32".into()))?;
    let flags = if truncated { FLAG_TRUNCATED } else { 0 };

    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&FILE_MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.push(codec);
    out.push(flags);
    out.extend_from_slice(&saved_at_unix_ms.to_le_bytes());
    out.extend_from_slice(&uncompressed_len.to_le_bytes());
    out.extend_from_slice(&compressed_len.to_le_bytes());
    let mut crc = crc32_update(0, &out[..24]);
    crc = crc32_update(crc, payload);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn decode_snapshot(
    raw: &[u8],
    max_uncompressed_bytes: usize,
) -> Result<ScrollbackSnapshot, ScrollbackStoreError> {
    if raw.len() < HEADER_LEN {
        return Err(ScrollbackStoreError::CorruptFile(
            "snapshot shorter than header".into(),
        ));
    }
    if raw[0..4] != FILE_MAGIC {
        return Err(ScrollbackStoreError::CorruptFile(
            "invalid magic header".into(),
        ));
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != FORMAT_VERSION {
        return Err(ScrollbackStoreError::UnsupportedVersion(version));
    }
    let codec = raw[6];
    let flags = raw[7];
    if flags & !FLAG_TRUNCATED != 0 {
        return Err(ScrollbackStoreError::CorruptFile(format!(
            "unsupported flags: 0x{flags:02x}"
        )));
    }
    let saved_at_unix_ms = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let uncompressed_len = u32::from_le_bytes(raw[16..20].try_into().unwrap()) as usize;
    let compressed_len = u32::from_le_bytes(raw[20..24].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(raw[24..28].try_into().unwrap());

    if uncompressed_len > max_uncompressed_bytes {
        return Err(ScrollbackStoreError::CorruptFile(format!(
            "declared uncompressed size {uncompressed_len} exceeds cap {max_uncompressed_bytes}"
        )));
    }
    let payload = &raw[HEADER_LEN..];
    if payload.len() != compressed_len {
        return Err(ScrollbackStoreError::CorruptFile(format!(
            "payload length mismatch: expected {compressed_len}, found {}",
            payload.len()
        )));
    }
    let mut actual_crc = crc32_update(0, &raw[..24]);
    actual_crc = crc32_update(actual_crc, payload);
    if actual_crc != expected_crc {
        return Err(ScrollbackStoreError::CorruptFile("CRC32 mismatch".into()));
    }

    let bytes = match codec {
        CODEC_RAW => {
            if payload.len() != uncompressed_len {
                return Err(ScrollbackStoreError::CorruptFile(
                    "raw codec length mismatch".into(),
                ));
            }
            payload.to_vec()
        }
        CODEC_LZ4_BLOCK => lz4_decompress_block(payload, uncompressed_len)?,
        other => {
            return Err(ScrollbackStoreError::CorruptFile(format!(
                "unsupported compression codec: {other}"
            )));
        }
    };

    Ok(ScrollbackSnapshot {
        bytes,
        saved_at_unix_ms,
        truncated: (flags & FLAG_TRUNCATED) != 0,
    })
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32_update(seed: u32, data: &[u8]) -> u32 {
    let mut crc = !seed;
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

// ---------------------------------------------------------------------------
// Pure-Rust LZ4 Block compressor & bounds-checked decompressor (RFC/spec)
// ---------------------------------------------------------------------------

const LZ4_HASH_LOG: usize = 12;
const LZ4_HASH_SIZE: usize = 1 << LZ4_HASH_LOG;
const LZ4_MIN_MATCH: usize = 4;
const LZ4_MAX_DISTANCE: usize = 65_535;
const LZ4_LAST_LITERALS: usize = 5;
const LZ4_MF_LIMIT: usize = 12;

#[inline]
fn lz4_hash4(input: &[u8], pos: usize) -> usize {
    let v = u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
    ((v.wrapping_mul(2_654_435_761)) >> (32 - LZ4_HASH_LOG)) as usize
}

fn lz4_write_extra_len(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

fn lz4_compress_block(input: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(input.len() / 2 + 16);
    if input.len() < LZ4_MF_LIMIT {
        lz4_emit_last_literals(&mut out, input);
        return out;
    }

    let mut table = vec![u32::MAX; LZ4_HASH_SIZE];
    let limit = input.len() - LZ4_LAST_LITERALS;
    let mflimit = input.len() - LZ4_MF_LIMIT;

    let mut anchor: usize = 0;
    let mut pos: usize = 0;

    while pos <= mflimit {
        let h = lz4_hash4(input, pos);
        let candidate = table[h];
        table[h] = pos as u32;

        if candidate != u32::MAX {
            let cand = candidate as usize;
            let distance = pos - cand;
            if distance >= 1
                && distance <= LZ4_MAX_DISTANCE
                && input[cand..cand + 4] == input[pos..pos + 4]
            {
                // Extend match up to `limit` (last 5 bytes remain literals per LZ4 block spec).
                let mut match_len = LZ4_MIN_MATCH;
                while pos + match_len < limit && input[cand + match_len] == input[pos + match_len] {
                    match_len += 1;
                }

                let lit_len = pos - anchor;
                let match_extra = match_len - LZ4_MIN_MATCH;
                let token = ((lit_len.min(15) as u8) << 4) | (match_extra.min(15) as u8);
                out.push(token);
                if lit_len >= 15 {
                    lz4_write_extra_len(&mut out, lit_len - 15);
                }
                out.extend_from_slice(&input[anchor..pos]);
                out.extend_from_slice(&(distance as u16).to_le_bytes());
                if match_extra >= 15 {
                    lz4_write_extra_len(&mut out, match_extra - 15);
                }

                pos += match_len;
                anchor = pos;
                continue;
            }
        }
        pos += 1;
    }

    lz4_emit_last_literals(&mut out, &input[anchor..]);
    out
}

fn lz4_emit_last_literals(out: &mut Vec<u8>, literals: &[u8]) {
    let lit_len = literals.len();
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        lz4_write_extra_len(out, lit_len - 15);
    }
    out.extend_from_slice(literals);
}

fn lz4_decompress_block(
    input: &[u8],
    expected_uncompressed_len: usize,
) -> Result<Vec<u8>, ScrollbackStoreError> {
    if expected_uncompressed_len == 0 {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        return Err(ScrollbackStoreError::CorruptFile(
            "non-empty LZ4 payload for empty snapshot".into(),
        ));
    }
    let mut out = Vec::with_capacity(expected_uncompressed_len);
    let mut cursor = 0usize;

    while cursor < input.len() {
        let token = input[cursor];
        cursor += 1;

        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                let Some(&extra) = input.get(cursor) else {
                    return Err(ScrollbackStoreError::CorruptFile(
                        "truncated LZ4 literal length".into(),
                    ));
                };
                cursor += 1;
                lit_len = lit_len.checked_add(usize::from(extra)).ok_or_else(|| {
                    ScrollbackStoreError::CorruptFile("LZ4 literal overflow".into())
                })?;
                if extra < 255 {
                    break;
                }
            }
        }

        let lit_end = cursor
            .checked_add(lit_len)
            .filter(|&end| end <= input.len())
            .ok_or_else(|| {
                ScrollbackStoreError::CorruptFile("truncated LZ4 literal payload".into())
            })?;
        if out
            .len()
            .checked_add(lit_len)
            .is_none_or(|n| n > expected_uncompressed_len)
        {
            return Err(ScrollbackStoreError::CorruptFile(
                "LZ4 literals exceed declared uncompressed size".into(),
            ));
        }
        out.extend_from_slice(&input[cursor..lit_end]);
        cursor = lit_end;

        if cursor == input.len() {
            break;
        }

        if cursor + 2 > input.len() {
            return Err(ScrollbackStoreError::CorruptFile(
                "truncated LZ4 match offset".into(),
            ));
        }
        let offset = usize::from(u16::from_le_bytes([input[cursor], input[cursor + 1]]));
        cursor += 2;
        if offset == 0 || offset > out.len() {
            return Err(ScrollbackStoreError::CorruptFile(
                "invalid LZ4 match offset".into(),
            ));
        }

        let mut match_len = usize::from(token & 0x0f) + LZ4_MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                let Some(&extra) = input.get(cursor) else {
                    return Err(ScrollbackStoreError::CorruptFile(
                        "truncated LZ4 match length".into(),
                    ));
                };
                cursor += 1;
                match_len = match_len.checked_add(usize::from(extra)).ok_or_else(|| {
                    ScrollbackStoreError::CorruptFile("LZ4 match overflow".into())
                })?;
                if extra < 255 {
                    break;
                }
            }
        }

        if out
            .len()
            .checked_add(match_len)
            .is_none_or(|n| n > expected_uncompressed_len)
        {
            return Err(ScrollbackStoreError::CorruptFile(
                "LZ4 match exceeds declared uncompressed size".into(),
            ));
        }
        // Byte-by-byte copy handles overlapping RLE matches (`offset < match_len`).
        for _ in 0..match_len {
            let byte = out[out.len() - offset];
            out.push(byte);
        }
    }

    if out.len() != expected_uncompressed_len {
        return Err(ScrollbackStoreError::CorruptFile(format!(
            "LZ4 output length mismatch: expected {expected_uncompressed_len}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Byte-safe, ANSI-preserving, idempotent secret redaction
// ---------------------------------------------------------------------------

/// Redacts sensitive credential/token patterns from raw terminal bytes before writing to disk.
///
/// Covers:
/// - PEM private key blocks (`-----BEGIN ... PRIVATE KEY-----` .. `-----END ...-----`, including
///   unclosed/truncated blocks)
/// - `Bearer <token>` and `Basic <token>` authorization headers/values
/// - `KEYFERRYX_SESSION_TOKEN` and sensitive env/config/JSON assignments (`*_TOKEN`, `*_API_KEY`,
///   `*_SECRET`, `*_PASSWORD`, `*_PRIVATE_KEY`, `*_ACCESS_KEY`, `"apiKey"`, `"access_token"`, etc.)
/// - Standalone API key & token shapes (`sk-...`, `sk_live_...`, `ghp_...`, `github_pat_...`,
///   `xoxb-...`, `glpat-...`, `AKIA...`, `ASIA...`, `AIza...`, JWTs `eyJ...`, `hf_...`,
///   `npm_...`, `pypi-...`, `gsk_...`, `pplx-...`)
/// - URL userinfo credentials (`scheme://user:password@host`)
///
/// Preserves ANSI escape sequences and arbitrary non-UTF-8 bytes; idempotent.
pub fn redact_scrollback_bytes(input: &[u8]) -> Vec<u8> {
    let pass1 = redact_pem_private_keys(input);
    redact_inline_credentials(&pass1)
}

fn redact_pem_private_keys(input: &[u8]) -> Vec<u8> {
    const BEGIN_PREFIX: &[u8] = b"-----BEGIN ";
    const END_PREFIX: &[u8] = b"-----END ";
    const DASHES: &[u8] = b"-----";

    let mut out = Vec::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(offset) = find_subslice(&input[cursor..], BEGIN_PREFIX) {
        let start = cursor + offset;
        let line_end = find_line_end(input, start);
        let header_line = trim_cr(&input[start..line_end]);
        let is_private_key = header_line.ends_with(DASHES)
            && header_line.len() <= 80
            && (find_subslice(header_line, b"PRIVATE KEY").is_some());

        if !is_private_key {
            out.extend_from_slice(&input[cursor..start + BEGIN_PREFIX.len()]);
            cursor = start + BEGIN_PREFIX.len();
            continue;
        }

        out.extend_from_slice(&input[cursor..start]);
        out.extend_from_slice(REDACTED_PRIVATE_KEY_MARKER.as_bytes());

        // Advance past the matching `-----END ... PRIVATE KEY-----` line, or to EOF if truncated.
        let mut search = line_end;
        let mut block_end = input.len();
        while let Some(end_off) = find_subslice(&input[search..], END_PREFIX) {
            let end_start = search + end_off;
            let end_line_end = find_line_end(input, end_start);
            let end_line = trim_cr(&input[end_start..end_line_end]);
            if end_line.ends_with(DASHES) && find_subslice(end_line, b"PRIVATE KEY").is_some() {
                block_end = end_line_end;
                break;
            }
            search = end_start + END_PREFIX.len();
        }
        cursor = block_end;
    }

    out.extend_from_slice(&input[cursor..]);
    out
}

fn redact_inline_credentials(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        // Never rewrite inside an ANSI CSI sequence (`ESC [ ... final_byte`).
        if input[i] == 0x1b && input.get(i + 1) == Some(&b'[') {
            let mut end = i + 2;
            while end < input.len() && !(0x40..=0x7e).contains(&input[end]) {
                end += 1;
            }
            if end < input.len() {
                end += 1;
            }
            out.extend_from_slice(&input[i..end]);
            i = end;
            continue;
        }

        // Preserve already-redacted markers verbatim for idempotency.
        if input[i..].starts_with(REDACTED_MARKER.as_bytes()) {
            out.extend_from_slice(REDACTED_MARKER.as_bytes());
            i += REDACTED_MARKER.len();
            continue;
        }
        if input[i..].starts_with(REDACTED_PRIVATE_KEY_MARKER.as_bytes()) {
            out.extend_from_slice(REDACTED_PRIVATE_KEY_MARKER.as_bytes());
            i += REDACTED_PRIVATE_KEY_MARKER.len();
            continue;
        }

        let prev_is_word = i > 0 && is_ascii_word(input[i - 1]);

        if !prev_is_word {
            // 1. Authorization header schemes: `Bearer <token>` / `Basic <token>`.
            if let Some((prefix_end, match_end)) = match_auth_scheme(input, i) {
                out.extend_from_slice(&input[i..prefix_end]);
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                i = match_end;
                continue;
            }

            // 2. URL userinfo credentials: `scheme://user:password@host`.
            if let Some((pass_start, pass_end)) = match_url_userinfo(input, i) {
                out.extend_from_slice(&input[i..pass_start]);
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                i = pass_end;
                continue;
            }

            // 3. `KEYFERRYX_SESSION_TOKEN=...`, env vars (`*_TOKEN=`, `*_API_KEY=`, `*_SECRET=`,
            //    `*_PASSWORD=`), and JSON `"api_key": "..."` / `"token": "..."` fields.
            if let Some((val_start, val_end)) = match_key_value_secret(input, i) {
                out.extend_from_slice(&input[i..val_start]);
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                i = val_end;
                continue;
            }

            // 4. Standalone API key / token / JWT shapes.
            if let Some(tok_end) = match_standalone_token(input, i) {
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                i = tok_end;
                continue;
            }
        }

        out.push(input[i]);
        i += 1;
    }

    out
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_auth_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn match_auth_scheme(input: &[u8], start: usize) -> Option<(usize, usize)> {
    let scheme_len = if starts_with_ignore_ascii_case(&input[start..], b"bearer") {
        6
    } else if starts_with_ignore_ascii_case(&input[start..], b"basic") {
        5
    } else {
        return None;
    };
    let mut j = start + scheme_len;
    let ws_start = j;
    while j < input.len() && matches!(input[j], b' ' | b'\t') {
        j += 1;
    }
    if j == ws_start {
        return None;
    }
    let tok_start = j;
    while j < input.len() && is_auth_token_byte(input[j]) {
        j += 1;
    }
    if j - tok_start < 8 {
        return None;
    }
    if j < input.len() && input[j].is_ascii_alphanumeric() {
        return None;
    }
    Some((tok_start, j))
}

fn match_url_userinfo(input: &[u8], start: usize) -> Option<(usize, usize)> {
    if !input[start].is_ascii_alphabetic() {
        return None;
    }
    let mut j = start + 1;
    while j < input.len()
        && j - start < 16
        && (input[j].is_ascii_alphanumeric() || matches!(input[j], b'+' | b'.' | b'-'))
    {
        j += 1;
    }
    if !input[j..].starts_with(b"://") {
        return None;
    }
    j += 3;
    let user_start = j;
    let mut colon_pos = None;
    while j < input.len() {
        let b = input[j];
        if b == b'@' {
            let colon = colon_pos?;
            let pass_start = colon + 1;
            if pass_start >= j || colon == user_start {
                return None;
            }
            if &input[pass_start..j] == REDACTED_MARKER.as_bytes() {
                return None;
            }
            return Some((pass_start, j));
        }
        if b == b':' && colon_pos.is_none() {
            colon_pos = Some(j);
            j += 1;
            continue;
        }
        if b.is_ascii_whitespace()
            || matches!(
                b,
                b'/' | b'<' | b'>' | b'|' | b'"' | b'\'' | 0x1b | b')' | b']'
            )
        {
            return None;
        }
        j += 1;
    }
    None
}

fn match_key_value_secret(input: &[u8], start: usize) -> Option<(usize, usize)> {
    let quoted_key = matches!(input[start], b'"' | b'\'');
    let quote_char = input[start];
    let key_start = if quoted_key { start + 1 } else { start };
    if key_start >= input.len() || !input[key_start].is_ascii_alphabetic() {
        return None;
    }
    let mut j = key_start;
    while j < input.len()
        && j - key_start < 64
        && (input[j].is_ascii_alphanumeric() || matches!(input[j], b'_' | b'-'))
    {
        j += 1;
    }
    let key = &input[key_start..j];
    if !is_sensitive_key_name(key, quoted_key) {
        return None;
    }
    if quoted_key {
        if input.get(j) != Some(&quote_char) {
            return None;
        }
        j += 1;
    }
    while j < input.len() && matches!(input[j], b' ' | b'\t') {
        j += 1;
    }
    let sep = *input.get(j)?;
    if sep != b'=' && sep != b':' {
        return None;
    }
    j += 1;
    while j < input.len() && matches!(input[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= input.len() {
        return None;
    }

    // Quoted value (`"..."` or `'...'`): redact inner value while keeping quotes.
    if matches!(input[j], b'"' | b'\'') {
        let vq = input[j];
        let val_start = j + 1;
        let mut k = val_start;
        while k < input.len() && input[k] != vq && !matches!(input[k], b'\n' | b'\r' | 0x1b) {
            if input[k] == b'\\' && k + 1 < input.len() {
                k += 2;
            } else {
                k += 1;
            }
        }
        if k == val_start || input.get(k) != Some(&vq) {
            return None;
        }
        if &input[val_start..k] == REDACTED_MARKER.as_bytes() {
            return None;
        }
        return Some((val_start, k));
    }

    // Bare value: stop at whitespace, quotes, escape, or common delimiters.
    let val_start = j;
    if input[val_start..].starts_with(REDACTED_MARKER.as_bytes()) {
        return None;
    }
    while j < input.len()
        && !input[j].is_ascii_whitespace()
        && !matches!(
            input[j],
            b'"' | b'\'' | b'`' | 0x1b | b',' | b';' | b'}' | b']' | b')' | b'>' | b'<'
        )
    {
        j += 1;
    }
    if j == val_start {
        return None;
    }
    // Avoid redacting trivial JSON/code keywords (`null`, `true`, `false`, `none`, `""`).
    let val = &input[val_start..j];
    if val.eq_ignore_ascii_case(b"null")
        || val.eq_ignore_ascii_case(b"true")
        || val.eq_ignore_ascii_case(b"false")
        || val.eq_ignore_ascii_case(b"none")
        || val.eq_ignore_ascii_case(b"undefined")
    {
        return None;
    }
    Some((val_start, j))
}

fn is_sensitive_key_name(key: &[u8], quoted_key: bool) -> bool {
    if key.len() < 5 {
        return false;
    }
    let normalized: Vec<u8> = key
        .iter()
        .map(|&b| {
            if b == b'-' {
                b'_'
            } else {
                b.to_ascii_uppercase()
            }
        })
        .collect();
    if normalized.as_slice() == b"KEYFERRYX_SESSION_TOKEN"
        || normalized.as_slice() == b"KEYFERRYX_TOKEN"
        || normalized.as_slice() == b"FERRYX_SESSION_TOKEN"
        || normalized.as_slice() == b"FERRYX_MACHINE_TOKEN"
        || normalized.as_slice() == b"FERRYX_AUTH_TOKEN"
    {
        return true;
    }
    const ENV_SUFFIXES: &[&[u8]] = &[
        b"_TOKEN",
        b"_API_KEY",
        b"_APIKEY",
        b"_SECRET",
        b"_SECRET_KEY",
        b"_PRIVATE_KEY",
        b"_ACCESS_KEY",
        b"_PASSWORD",
        b"_PASSWD",
        b"_CLIENT_SECRET",
        b"_AUTH_KEY",
    ];
    if ENV_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
    {
        // Unquoted env/config keys need an uppercase-looking or underscore-separated shape so
        // ordinary prose isn't hit; quoted JSON keys accept any casing.
        return quoted_key
            || key
                .iter()
                .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            || key.contains(&b'_')
            || key.contains(&b'-');
    }
    if quoted_key {
        return matches!(
            normalized.as_slice(),
            b"TOKEN"
                | b"APIKEY"
                | b"API_KEY"
                | b"ACCESS_TOKEN"
                | b"ACCESSTOKEN"
                | b"REFRESH_TOKEN"
                | b"REFRESHTOKEN"
                | b"SESSION_TOKEN"
                | b"SESSIONTOKEN"
                | b"SECRET"
                | b"PASSWORD"
                | b"PASSWD"
                | b"PRIVATE_KEY"
                | b"PRIVATEKEY"
                | b"AUTHORIZATION"
        );
    }
    false
}

fn match_standalone_token(input: &[u8], start: usize) -> Option<usize> {
    let slice = &input[start..];

    // JWT: `eyJ<hdr>.<payload>.<sig>`
    if slice.starts_with(b"eyJ") {
        let mut j = start + 3;
        let p1 = scan_jwt_segment(input, j);
        if p1 - start >= 11 && input.get(p1) == Some(&b'.') {
            j = p1 + 1;
            let p2 = scan_jwt_segment(input, j);
            if p2 - j >= 8 && input.get(p2) == Some(&b'.') {
                let s3 = p2 + 1;
                let p3 = scan_jwt_segment(input, s3);
                if p3 - s3 >= 8 && !next_is_word(input, p3) {
                    return Some(p3);
                }
            }
        }
    }

    // AWS Access Key IDs: `AKIA` / `ASIA` + 16 uppercase alphanumerics.
    if (slice.starts_with(b"AKIA") || slice.starts_with(b"ASIA"))
        && slice.len() >= 20
        && slice[4..20]
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && !next_is_word(input, start + 20)
    {
        return Some(start + 20);
    }

    // Slack tokens: `xox[baprs]-[A-Za-z0-9-]{10,}`
    if slice.len() >= 15
        && slice.starts_with(b"xox")
        && matches!(slice[3], b'b' | b'a' | b'p' | b'r' | b's' | b'd')
        && slice[4] == b'-'
    {
        let end = scan_while(input, start + 5, |b| b.is_ascii_alphanumeric() || b == b'-');
        if end - (start + 5) >= 10 && !next_is_word(input, end) {
            return Some(end);
        }
    }

    // Prefixed provider tokens: (prefix, min_suffix_len, allow_dash, allow_underscore)
    const PREFIXES: &[(&[u8], usize, bool, bool)] = &[
        (b"github_pat_", 16, false, true),
        (b"ghp_", 16, false, false),
        (b"gho_", 16, false, false),
        (b"ghu_", 16, false, false),
        (b"ghs_", 16, false, false),
        (b"ghr_", 16, false, false),
        (b"sk-ant-", 12, true, true),
        (b"sk-proj-", 12, true, true),
        (b"sk-", 12, true, true),
        (b"sk_live_", 12, false, true),
        (b"sk_test_", 12, false, true),
        (b"rk_live_", 12, false, true),
        (b"rk_test_", 12, false, true),
        (b"glpat-", 12, true, true),
        (b"AIza", 30, true, true),
        (b"npm_", 16, false, false),
        (b"pypi-", 16, true, true),
        (b"hf_", 16, false, false),
        (b"gsk_", 16, false, false),
        (b"pplx-", 16, true, true),
    ];

    for &(prefix, min_len, allow_dash, allow_underscore) in PREFIXES {
        if slice.starts_with(prefix) {
            let body_start = start + prefix.len();
            let end = scan_while(input, body_start, |b| {
                b.is_ascii_alphanumeric()
                    || (allow_dash && b == b'-')
                    || (allow_underscore && b == b'_')
            });
            if end - body_start >= min_len && !next_is_word(input, end) {
                return Some(end);
            }
        }
    }

    None
}

fn scan_jwt_segment(input: &[u8], start: usize) -> usize {
    scan_while(input, start, |b| {
        b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
    })
}

fn scan_while(input: &[u8], mut pos: usize, pred: impl Fn(u8) -> bool) -> usize {
    while pos < input.len() && pred(input[pos]) {
        pos += 1;
    }
    pos
}

fn next_is_word(input: &[u8], pos: usize) -> bool {
    input.get(pos).is_some_and(|&b| is_ascii_word(b))
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0usize;
    while let Some(offset) = memchr::memchr(first, &haystack[i..]) {
        let pos = i + offset;
        if pos + needle.len() > haystack.len() {
            return None;
        }
        if &haystack[pos..pos + needle.len()] == needle {
            return Some(pos);
        }
        i = pos + 1;
    }
    None
}

fn find_line_end(input: &[u8], start: usize) -> usize {
    match memchr::memchr(b'\n', &input[start..]) {
        Some(off) => start + off + 1,
        None => input.len(),
    }
}

fn trim_cr(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_hub::TerminalOutputHub;

    #[test]
    fn compresses_and_roundtrips_terminal_scrollback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());
        let mut raw = Vec::new();
        for i in 0..800 {
            raw.extend_from_slice(
                format!(
                    "\x1b[32m[info]\x1b[0m build step {i:04}: compiling ferryx-terminal...\r\n"
                )
                .as_bytes(),
            );
        }
        let saved = store
            .save_blocking_at(
                "550e8400-e29b-41d4-a716-446655440000",
                &raw,
                1_800_000_000_000,
            )
            .expect("save scrollback");
        assert!(!saved.truncated);
        assert_eq!(saved.bytes, raw);
        assert_eq!(saved.saved_at_unix_ms, 1_800_000_000_000);

        let disk_path = store
            .snapshot_path("550e8400-e29b-41d4-a716-446655440000")
            .unwrap();
        let on_disk_len = fs::metadata(&disk_path).unwrap().len() as usize;
        assert!(
            on_disk_len < raw.len() / 2,
            "expected significant compression: on_disk={on_disk_len}, raw={}",
            raw.len()
        );

        let loaded = store
            .load_blocking("550e8400-e29b-41d4-a716-446655440000")
            .expect("load")
            .expect("snapshot exists");
        assert_eq!(loaded, saved);
    }

    #[test]
    fn truncates_tail_at_per_session_cap_and_marks_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::with_limits(
            dir.path().join(SCROLLBACK_DIR_NAME),
            1024,
            1024 * 1024,
        );

        let mut raw = Vec::new();
        for i in 0..200 {
            raw.extend_from_slice(format!("line-{i:04}: alpha beta gamma\r\n").as_bytes());
        }
        assert!(raw.len() > 1024);

        let saved = store
            .save_blocking_at("sess-cap", &raw, 1_700_000_000_000)
            .unwrap();
        assert!(saved.truncated);
        assert!(saved.bytes.len() <= 1024);
        assert!(saved.bytes.ends_with(b"line-0199: alpha beta gamma\r\n"));

        let loaded = store.load_blocking("sess-cap").unwrap().unwrap();
        assert!(loaded.truncated);
        assert_eq!(loaded.bytes, saved.bytes);
    }

    #[test]
    fn enforces_global_lru_eviction_across_sessions() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Use incompressible pseudo-random payloads so on-disk sizes are predictable.
        let make_payload = |seed: u8| -> Vec<u8> {
            let mut x: u32 = u32::from(seed).wrapping_mul(2654435761) ^ 0xA5A5_5A5A;
            (0..4096)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    // Keep printable ASCII avoiding accidental secret prefixes.
                    b'a' + (x % 26) as u8
                })
                .collect()
        };

        // Cap total budget at ~9 KiB so at most 2 ~4 KiB snapshots fit simultaneously.
        let store = ScrollbackDiskStore::with_limits(
            dir.path().join(SCROLLBACK_DIR_NAME),
            16 * 1024,
            9 * 1024,
        );

        store
            .save_blocking_at("sess-1", &make_payload(1), 1000)
            .unwrap();
        store
            .save_blocking_at("sess-2", &make_payload(2), 2000)
            .unwrap();
        // Touch sess-1 via load so sess-2 becomes the LRU victim.
        assert!(store.load_blocking("sess-1").unwrap().is_some());
        store
            .save_blocking_at("sess-3", &make_payload(3), 3000)
            .unwrap();

        assert!(
            store.load_blocking("sess-2").unwrap().is_none(),
            "least-recently-used sess-2 should be evicted"
        );
        assert!(
            store.load_blocking("sess-1").unwrap().is_some(),
            "recently accessed sess-1 should survive"
        );
        assert!(
            store.load_blocking("sess-3").unwrap().is_some(),
            "newly saved sess-3 should survive"
        );
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_session_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "..\\escape",
            "a/b",
            "a\\b",
            "/etc/passwd",
            ".hidden",
            "-leading-dash",
            "has space",
            "bad:colon",
            "null\0byte",
            "CON",
            "nul",
            "COM1",
            &"a".repeat(129),
        ] {
            assert!(
                matches!(
                    store.save_blocking(bad, b"hello"),
                    Err(ScrollbackStoreError::InvalidSessionId(_))
                ),
                "expected InvalidSessionId for save({bad:?})"
            );
            assert!(
                matches!(
                    store.load_blocking(bad),
                    Err(ScrollbackStoreError::InvalidSessionId(_))
                ),
                "expected InvalidSessionId for load({bad:?})"
            );
            assert!(
                matches!(
                    store.delete_blocking(bad),
                    Err(ScrollbackStoreError::InvalidSessionId(_))
                ),
                "expected InvalidSessionId for delete({bad:?})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn enforces_owner_only_permissions_on_dir_and_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());
        store
            .save_blocking("perm-session", b"hello terminal\r\n")
            .unwrap();

        let root_mode = fs::metadata(store.root()).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700, "directory must be 0o700");

        let file_path = store.snapshot_path("perm-session").unwrap();
        let file_mode = fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "snapshot file must be 0o600");
    }

    #[test]
    fn redacts_sensitive_credentials_before_writing_to_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());

        let openai_tok = concat!("sk-proj-", "abcdef1234567890XYZ");
        let gh_tok = concat!("ghp_", "1234567890abcdef1234567890abcdef");
        let slack_tok = concat!("xoxb-", "1234567890-abcdef123456");
        let aws_tok = concat!("AKIA", "IOSFODNN7EXAMPLE");
        let sample = format!(
            concat!(
                "\x1b[36m$ env\x1b[0m\r\n",
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig1234567890\r\n",
                "KEYFERRYX_SESSION_TOKEN=kfx_super_secret_session_tok_987654\r\n",
                "export OPENAI_API_KEY=\"{openai_tok}\"\r\n",
                "GITHUB_TOKEN={gh_tok}\r\n",
                "slack {slack_tok}\r\n",
                "aws {aws_tok}\r\n",
                "curl https://alice:s3cr3tpass@db.example.com/v1\r\n",
                "{{\"api_key\": \"raw_json_secret_value\"}}\r\n",
                "-----BEGIN OPENSSH ", "PRIVATE KEY-----\r\n",
                "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\r\n",
                "-----END OPENSSH ", "PRIVATE KEY-----\r\n",
                "normal output stays visible\r\n",
            ),
            openai_tok = openai_tok,
            gh_tok = gh_tok,
            slack_tok = slack_tok,
            aws_tok = aws_tok,
        );

        let saved = store
            .save_blocking("redact-sess", sample.as_bytes())
            .unwrap();
        let text = String::from_utf8_lossy(&saved.bytes);

        for leaked in [
            "eyJhbGciOiJIUzI1NiJ9",
            "kfx_super_secret_session_tok_987654",
            openai_tok,
            gh_tok,
            slack_tok,
            aws_tok,
            "s3cr3tpass",
            "raw_json_secret_value",
            "b3BlbnNzaC1rZXktdjE",
        ] {
            assert!(
                !text.contains(leaked),
                "secret {leaked:?} leaked into redacted output:\n{text}"
            );
        }

        // Verify raw on-disk file doesn't contain any unredacted secret either.
        let raw_on_disk = fs::read(store.snapshot_path("redact-sess").unwrap()).unwrap();
        assert!(
            find_subslice(&raw_on_disk, b"kfx_super_secret").is_none(),
            "secret must never reach disk"
        );

        // Preserve labels, ANSI escapes, and normal output.
        assert!(text.contains("\x1b[36m$ env\x1b[0m"));
        assert!(text.contains("Authorization: Bearer [REDACTED]"));
        assert!(text.contains("KEYFERRYX_SESSION_TOKEN=[REDACTED]"));
        assert!(text.contains("https://alice:[REDACTED]@db.example.com/v1"));
        assert!(text.contains(REDACTED_PRIVATE_KEY_MARKER));
        assert!(text.contains("normal output stays visible"));

        // Redaction must be idempotent.
        assert_eq!(redact_scrollback_bytes(&saved.bytes), saved.bytes);
    }

    #[test]
    fn fails_closed_on_corrupt_truncated_and_future_version_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());
        store
            .save_blocking_at("good", b"hello world\r\n", 1_700_000_000_000)
            .unwrap();
        let good_bytes = fs::read(store.snapshot_path("good").unwrap()).unwrap();

        // 1. Wrong magic
        let mut bad_magic = good_bytes.clone();
        bad_magic[0] = b'X';
        fs::write(store.snapshot_path("bad-magic").unwrap(), &bad_magic).unwrap();
        assert!(matches!(
            store.load_blocking("bad-magic"),
            Err(ScrollbackStoreError::CorruptFile(_))
        ));

        // 2. Future version (v99)
        let mut future = good_bytes.clone();
        future[4..6].copy_from_slice(&99u16.to_le_bytes());
        fs::write(store.snapshot_path("future-ver").unwrap(), &future).unwrap();
        assert!(matches!(
            store.load_blocking("future-ver"),
            Err(ScrollbackStoreError::UnsupportedVersion(99))
        ));

        // 3. Bit flip in payload (CRC mismatch)
        let mut flipped = good_bytes.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        fs::write(store.snapshot_path("bit-flip").unwrap(), &flipped).unwrap();
        assert!(matches!(
            store.load_blocking("bit-flip"),
            Err(ScrollbackStoreError::CorruptFile(_))
        ));

        // 4. Truncated file
        fs::write(store.snapshot_path("trunc").unwrap(), &good_bytes[..10]).unwrap();
        assert!(matches!(
            store.load_blocking("trunc"),
            Err(ScrollbackStoreError::CorruptFile(_))
        ));

        // 5. Missing file returns Ok(None)
        assert_eq!(store.load_blocking("does-not-exist").unwrap(), None);
    }

    #[tokio::test]
    async fn async_save_load_delete_and_recovery_fail_closed_run_via_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::under_data_dir(dir.path());

        let saved = store
            .save("async-sess".into(), b"prompt$ ls\r\nfile.rs\r\n".to_vec())
            .await
            .expect("async save");
        assert_eq!(saved.bytes, b"prompt$ ls\r\nfile.rs\r\n");

        let loaded = store
            .load("async-sess".into())
            .await
            .expect("async load")
            .unwrap();
        assert_eq!(loaded, saved);

        // Corrupt the file and confirm `load_for_recovery` fails closed with `None`.
        fs::write(
            store.snapshot_path("async-sess").unwrap(),
            b"not-a-valid-snapshot",
        )
        .unwrap();
        assert!(store.load_for_recovery("async-sess".into()).await.is_none());

        assert!(store
            .delete("async-sess".into())
            .await
            .expect("async delete"));
        assert!(!store
            .delete("async-sess".into())
            .await
            .expect("second delete"));
    }

    #[test]
    fn utc_timestamp_and_preload_separator_render_in_retained_history_and_screen_mirror() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00:00 UTC");
        // 2027-01-02 04:47:32 UTC = 1798865252000 ms
        assert_eq!(
            format_utc_timestamp(1_798_865_252_000),
            "2027-01-02 04:47:32 UTC"
        );
        let sep = format_restored_separator(1_798_865_252_000);
        assert_eq!(
            sep,
            "\r\n\x1b[2m─── Session restored after restart (2027-01-02 04:47:32 UTC) ───\x1b[0m\r\n"
        );

        let hub = TerminalOutputHub::new(512 * 1024);
        let _rx = hub.register_session("restored-1");
        hub.record_initial_size("restored-1", 80, 24);
        // Include a BEL and a device query (`CSI c`) to verify preload mutes alerts and strips queries.
        assert!(hub.preload_scrollback(
            "restored-1",
            &ScrollbackSnapshot {
                bytes: b"\x1b[31mprior output\x07\x1b[c".to_vec(),
                saved_at_unix_ms: 1_798_865_252_000,
                truncated: false,
            },
        ));
        // Check alerts immediately after preload (before any live publish drains them).
        let alerts = hub.take_terminal_alerts("restored-1").unwrap();
        assert!(alerts.is_empty(), "preloaded BEL must be muted");

        hub.enable_program_status("restored-1");
        hub.publish("restored-1", b"fresh prompt$ ".as_slice());

        // Native WGPU / full replay path sees prior scrollback + dim separator + live output,
        // without the stripped `CSI c` device query.
        let (attachment, _, _) = hub
            .subscribe_with_screen_mirror_for_owner("restored-1", None, true)
            .expect("attach");
        let replayed = String::from_utf8_lossy(&attachment.snapshot.history);
        assert!(replayed.contains("prior output"));
        assert!(
            !replayed.contains("\x1b[c"),
            "device query must be stripped"
        );
        assert!(
            replayed.contains("\r\n\x1b[2m─── Session restored after restart (2027-01-02 04:47:32 UTC) ───\x1b[0m\r\n"),
            "missing separator in replay: {replayed:?}"
        );
        assert!(replayed.ends_with("fresh prompt$ "));

        // Mobile / ScreenMirror path sees prior scrollback + separator + fresh output.
        let screen = hub
            .visible_screen_text("restored-1")
            .expect("visible screen");
        assert!(
            screen.text.contains("prior output"),
            "screen: {}",
            screen.text
        );
        assert!(
            screen
                .text
                .contains("─── Session restored after restart (2027-01-02 04:47:32 UTC) ───"),
            "screen missing separator: {}",
            screen.text
        );
        assert!(
            screen.text.contains("fresh prompt$"),
            "screen: {}",
            screen.text
        );

        // `scrollback_snapshot_bytes` returns the text timeline and advances its revision on output.
        let (snap1, seq1, _) = hub
            .scrollback_snapshot_bytes("restored-1")
            .expect("snapshot");
        assert!(String::from_utf8_lossy(&snap1).contains("fresh prompt$ "));
        hub.publish("restored-1", b"ls\r\n".as_slice());
        let (snap2, seq2, _) = hub
            .scrollback_snapshot_bytes("restored-1")
            .expect("snapshot2");
        assert!(seq2 > seq1);
        assert!(String::from_utf8_lossy(&snap2).contains("ls\r\n"));
    }

    #[test]
    fn a_partial_snapshot_is_restored_with_one_gap_and_stays_partial_when_saved_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ScrollbackDiskStore::with_limits(dir.path().to_path_buf(), 32, 1024 * 1024);
        let cut = store
            .save_blocking("cut", b"an early line that is cut off\r\nthe last line\r\n")
            .unwrap();
        assert!(cut.truncated);
        let whole = store.save_blocking("whole", b"short\r\n").unwrap();
        assert!(!whole.truncated);

        let hub = TerminalOutputHub::new(512 * 1024);
        let restore = |id: &str, snapshot: &ScrollbackSnapshot| {
            drop(hub.register_session(id));
            hub.record_initial_size(id, 80, 24);
            assert!(hub.preload_scrollback(id, snapshot));
            let (attachment, _, _) = hub
                .subscribe_with_screen_mirror_for_owner(id, Some(1), false)
                .expect("attach");
            let (bytes, _, missing_output) = hub.scrollback_snapshot_bytes(id).expect("history");
            (attachment.snapshot.gap, bytes, missing_output)
        };
        let seams = |bytes: &[u8]| {
            String::from_utf8_lossy(bytes)
                .matches("output stream gap")
                .count()
        };

        let (gap, bytes, missing_output) = restore("whole-again", &whole);
        assert_eq!((gap, seams(&bytes), missing_output), (None, 0, false));

        let (gap, bytes, missing_output) = restore("cut-again", &cut);
        assert!(gap.is_some());
        assert!(missing_output);
        assert_eq!(seams(&bytes), 1);

        // The next restart restores what this one saved, without stacking a second seam.
        let again = ScrollbackSnapshot {
            bytes,
            saved_at_unix_ms: cut.saved_at_unix_ms,
            truncated: true,
        };
        let (gap, bytes, _) = restore("cut-twice", &again);
        assert!(gap.is_some());
        assert_eq!(seams(&bytes), 1);
    }

    #[test]
    fn lz4_roundtrip_handles_rle_empty_short_and_large_inputs() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"a".to_vec(),
            b"short text!".to_vec(),
            vec![b'Z'; 10_000], // heavy RLE overlap (offset = 1)
            b"abcabcabcabcabcabcabcabcabc".repeat(500),
            (0u8..=255).cycle().take(65_536).collect(),
        ];
        for case in cases {
            let compressed = lz4_compress_block(&case);
            let decompressed = lz4_decompress_block(&compressed, case.len()).expect("decompress");
            assert_eq!(decompressed, case);
        }
    }
}
