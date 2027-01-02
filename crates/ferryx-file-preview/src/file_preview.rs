//! Bounded read-only file preview capabilities and loopback range service
//! (plan task 1 of `.omo/plans/file-previews.md`).
//!
//! What this module owns:
//! - `cmd_file_preview_open` / `_open_child` / `_open_child_document` / `_close`:
//!   the desktop IPC surface. Registration in `lib.rs` belongs to task 6.
//! - [`FilePreviewService`]: the handle registry plus a dedicated Axum listener
//!   bound to `127.0.0.1:0` that serves capability URLs for image/video bodies.
//!
//! Security model:
//! - A capability handle is 256 bits of OS randomness. It carries no path, and
//!   the URL exposes nothing but the handle.
//! - Every handle retains the opened file descriptor. Symlinks are resolved once
//!   at open; replacing or deleting the path afterwards can never redirect a
//!   handle to another inode. A size change on the retained inode is reported as
//!   `FileChanged` and requires an explicit reload.
//! - Only the desktop root window (`main`) may hold capabilities; untrusted
//!   child webviews (`browser-*`) are refused. Closing a handle or destroying a
//!   window revokes it, and in-flight delivery stops at the next 64 KiB chunk.
//! - The HTTP surface is GET/HEAD only, checks the exact `Host` authority and an
//!   allowlisted `Origin` (absent `Origin` stays allowed for native media
//!   elements), never emits a wildcard CORS header and never lists a directory.
//!
//! All filesystem work happens on the blocking pool via `ferryx_foundation::blocking::run_blocking`;
//! nothing here reads a file on the async reactor.
pub use crate::contract::FilePreviewTarget;
use crate::contract::{
    limits, preview_error, FilePreviewEncoding, FilePreviewErrorReason, FilePreviewKind,
    FilePreviewPayload, FilePreviewResolved,
};
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::{on, MethodFilter};
use axum::Router;
use ferryx_foundation::blocking::run_blocking;
pub use ferryx_foundation::file_preview_text::{count_lines, decode_text, is_binary_plist};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::preview_assets::{read_asset, resolve_asset_chain, AssetBody, AssetError};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Origins the capability server answers to. Never a wildcard.
const ALLOWED_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

/// Vite dev server origins. Only a debug build loads its UI from there; a
/// release build must not trust whatever local app happens to own port 5173.
const DEV_ORIGINS: &[&str] = &["http://127.0.0.1:5173", "http://localhost:5173"];

/// Extensions that name a media/document format this preview deliberately does
/// not support. They are refused as `UnsupportedFormat` instead of being
/// mis-decoded as text.
const UNSUPPORTED_EXTENSIONS: &[&str] = &[
    "heic", "heif", "avif", "tiff", "tif", "icns", "psd", "mkv", "avi", "wmv", "flv", "mpg",
    "mpeg", "3gp", "zip", "gz", "bz2", "xz", "tar", "7z", "rar", "exe", "dll", "so", "dylib",
    "wasm", "bin", "class", "jar", "o", "a", "pyc", "woff", "woff2", "ttf", "otf",
];

// ---------------------------------------------------------------- pure logic

/// Outcome of parsing a single HTTP `Range` header against a known length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeOutcome {
    /// Inclusive byte offsets, already clamped to the file.
    Satisfiable { start: u64, end: u64 },
    /// Syntactically valid but not satisfiable: the caller answers 416 with
    /// `bytes */length`.
    Unsatisfiable,
    /// Unsupported per RFC 9110: unknown units, multiple ranges, or a
    /// malformed specifier. The caller ignores the header and serves 200.
    Ignored,
}

/// Parses `bytes=start-end`, `bytes=start-` and `bytes=-suffix`.
///
/// RFC 9110 conformance: multiple ranges, non-`bytes` units, reversed bounds and
/// malformed numbers are [`RangeOutcome::Ignored`] (serve 200). Only offsets at
/// or past EOF and zero suffix lengths are [`RangeOutcome::Unsatisfiable`] (416). and `bytes */length`.
pub fn parse_range_header(raw: &str, len: u64) -> RangeOutcome {
    // RFC 9110 14.2: a server that does not support a ranges-specifier
    // IGNORES it. Only a well-formed single `bytes=` range that lands past
    // EOF (or a zero suffix length) is unsatisfiable and answered with 416.
    let Some(spec) = raw.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Ignored;
    };
    if spec.contains(',') {
        return RangeOutcome::Ignored;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeOutcome::Ignored;
    };
    let (first, last) = (first.trim(), last.trim());
    let parse = |value: &str| value.parse::<u64>().ok();

    let (start, end) = match (first.is_empty(), last.is_empty()) {
        // suffix form: last `n` bytes
        (true, false) => {
            let Some(suffix) = parse(last) else {
                return RangeOutcome::Ignored;
            };
            if suffix == 0 || len == 0 {
                return RangeOutcome::Unsatisfiable;
            }
            (len.saturating_sub(suffix), len - 1)
        }
        // open-ended form: from `start` to EOF
        (false, true) => {
            let Some(start) = parse(first) else {
                return RangeOutcome::Ignored;
            };
            if start >= len {
                return RangeOutcome::Unsatisfiable;
            }
            (start, len - 1)
        }
        // closed form
        (false, false) => {
            let (Some(start), Some(end)) = (parse(first), parse(last)) else {
                return RangeOutcome::Ignored;
            };
            if start > end {
                // RFC 9110 14.1.2: last-byte-pos < first-byte-pos is invalid -> ignored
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

fn extension_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Content class for a file name, or `None` when the format is explicitly not
/// previewable. Unknown extensions are treated as text. SVG is an image via
/// `<img>`, never an active document, so scripts in the file do not run. HTML is
/// its own class because it is rendered in a sandboxed frame from decoded source
/// rather than fetched through a capability URL.
pub fn classify_extension(name: &str) -> Option<FilePreviewKind> {
    let ext = extension_of(name);
    match ext.as_str() {
        "md" | "markdown" => Some(FilePreviewKind::Markdown),
        "html" | "htm" | "xhtml" => Some(FilePreviewKind::Html),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" => {
            Some(FilePreviewKind::Image)
        }
        "mp4" | "m4v" | "mov" | "webm" | "ogv" => Some(FilePreviewKind::Video),
        "mp3" | "m4a" | "wav" | "flac" | "aac" | "ogg" | "opus" | "oga" => {
            Some(FilePreviewKind::Audio)
        }
        "pdf" => Some(FilePreviewKind::Pdf),
        other if UNSUPPORTED_EXTENSIONS.contains(&other) => None,
        _ => Some(FilePreviewKind::Text),
    }
}

/// Returns true if the file name has an extension that matches an explicit arm in
/// [`classify_extension`] (including explicitly unsupported extensions).
/// Fallback extensions that default to [`FilePreviewKind::Text`] return false.
pub fn is_explicit_classify_extension(name: &str) -> bool {
    let ext = extension_of(name);
    matches!(
        ext.as_str(),
        "md" | "markdown"
            | "html"
            | "htm"
            | "xhtml"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "svg"
            | "mp4"
            | "m4v"
            | "mov"
            | "webm"
            | "ogv"
            | "mp3"
            | "m4a"
            | "wav"
            | "flac"
            | "aac"
            | "ogg"
            | "opus"
            | "oga"
            | "pdf"
    ) || UNSUPPORTED_EXTENSIONS.contains(&ext.as_str())
}

/// Allowlisted video MIME for a recognised container. Recognising a container is
/// not a codec guarantee; playback support stays a runtime question.
pub fn video_media_type(name: &str) -> Option<&'static str> {
    match extension_of(name).as_str() {
        "mp4" | "m4v" => Some("video/mp4"),
        "mov" => Some("video/quicktime"),
        "webm" => Some("video/webm"),
        "ogv" => Some("video/ogg"),
        _ => None,
    }
}

pub fn audio_media_type(name: &str) -> Option<&'static str> {
    match extension_of(name).as_str() {
        "mp3" => Some("audio/mpeg"),
        "m4a" | "aac" => Some("audio/mp4"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "ogg" | "opus" | "oga" => Some("audio/ogg"),
        _ => None,
    }
}

/// Image format and pixel dimensions read from the real file signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSignature {
    pub media_type: &'static str,
    pub width: u64,
    pub height: u64,
}

fn be16(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]) as u64)
}

fn be32(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u32::from_be_bytes([
        *bytes.get(at)?,
        *bytes.get(at + 1)?,
        *bytes.get(at + 2)?,
        *bytes.get(at + 3)?,
    ]) as u64)
}

fn le16(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]) as u64)
}

fn le24(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u32::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?, 0]) as u64)
}

/// Identifies PNG/JPEG/GIF/WebP from the header bytes and extracts the frame
/// dimensions, so the pixel bound is checked before the client ever decodes.
/// A file whose signature does not match one of the four baseline formats is
/// refused, regardless of its extension.
pub fn image_signature(bytes: &[u8]) -> Option<ImageSignature> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        if &bytes.get(12..16)? != b"IHDR" {
            return None;
        }
        return Some(ImageSignature {
            media_type: "image/png",
            width: be32(bytes, 16)?,
            height: be32(bytes, 20)?,
        });
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageSignature {
            media_type: "image/gif",
            width: le16(bytes, 6)?,
            height: le16(bytes, 8)?,
        });
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        return webp_signature(bytes);
    }
    if bytes.starts_with(b"\xFF\xD8") {
        return jpeg_signature(bytes);
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        let width = i32::from_le_bytes(bytes[18..22].try_into().ok()?);
        let height = i32::from_le_bytes(bytes[22..26].try_into().ok()?);
        if width > 0 && height != 0 {
            return Some(ImageSignature {
                media_type: "image/bmp",
                width: width as u64,
                height: height.unsigned_abs() as u64,
            });
        }
    }
    if bytes.len() >= 8 && bytes.starts_with(b"\x00\x00\x01\x00") {
        let width = match bytes[6] {
            0 => 256,
            n => u64::from(n),
        };
        let height = match bytes[7] {
            0 => 256,
            n => u64::from(n),
        };
        return Some(ImageSignature {
            media_type: "image/x-icon",
            width,
            height,
        });
    }
    if svg_probe(bytes) {
        return Some(ImageSignature {
            media_type: "image/svg+xml",
            width: 1,
            height: 1,
        });
    }
    None
}

/// Sniffs content prefix for Image, PDF, Video, or Audio signatures when the file extension
/// does not identify a specific preview kind.
pub fn sniff_media_kind(prefix: &[u8]) -> Option<(FilePreviewKind, &'static str)> {
    if let Some(sig) = image_signature(prefix) {
        if matches!(
            sig.media_type,
            "image/png" | "image/gif" | "image/jpeg" | "image/webp"
        ) {
            return Some((FilePreviewKind::Image, sig.media_type));
        }
    }
    if prefix.starts_with(b"%PDF-") {
        return Some((FilePreviewKind::Pdf, "application/pdf"));
    }
    // ISO BMFF (`ftyp` box at offset 4): allowlist MP4 / M4V / QuickTime MOV / M4A brands so
    // non-video ISO BMFF containers (HEIC `heic`/`mif1`, AVIF `avif`, JP2, 3GP) stay rejected.
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        return match &prefix[8..12] {
            b"qt  " => Some((FilePreviewKind::Video, "video/quicktime")),
            b"M4A " | b"M4B " => Some((FilePreviewKind::Audio, "audio/mp4")),
            b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42"
            | b"avc1" | b"M4V " | b"dash" | b"MSNV" | b"f4v " | b"mp71" => {
                Some((FilePreviewKind::Video, "video/mp4"))
            }
            _ => None,
        };
    }
    // WebM EBML header with `webm` DocType within the header probe.
    if prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) && prefix.windows(4).any(|w| w == b"webm") {
        return Some((FilePreviewKind::Video, "video/webm"));
    }
    if prefix.starts_with(b"OggS") {
        return Some((FilePreviewKind::Audio, "audio/ogg"));
    }
    if prefix.len() >= 12 && prefix.starts_with(b"RIFF") && &prefix[8..12] == b"WAVE" {
        return Some((FilePreviewKind::Audio, "audio/wav"));
    }
    if prefix.starts_with(b"fLaC") {
        return Some((FilePreviewKind::Audio, "audio/flac"));
    }
    if prefix.starts_with(b"ID3") {
        return Some((FilePreviewKind::Audio, "audio/mpeg"));
    }
    None
}

/// Sniffs content prefix for Image or PDF signatures when the file extension
/// does not identify a specific preview kind. Only unambiguous magic numbers
/// count: source files that merely contain `<svg` or start with "BM" stay text.
pub fn sniff_kind(prefix: &[u8]) -> Option<FilePreviewKind> {
    let strong_image = image_signature(prefix).is_some_and(|signature| {
        matches!(
            signature.media_type,
            "image/png" | "image/gif" | "image/jpeg" | "image/webp"
        )
    });
    if strong_image {
        Some(FilePreviewKind::Image)
    } else if prefix.starts_with(b"%PDF-") {
        Some(FilePreviewKind::Pdf)
    } else {
        None
    }
}

fn svg_probe(bytes: &[u8]) -> bool {
    let end = bytes.len().min(512);
    let text = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
    text.contains("<svg")
}

fn webp_signature(bytes: &[u8]) -> Option<ImageSignature> {
    match bytes.get(12..16)? {
        b"VP8X" => Some(ImageSignature {
            media_type: "image/webp",
            width: le24(bytes, 24)? + 1,
            height: le24(bytes, 27)? + 1,
        }),
        b"VP8 " => {
            if bytes.get(23..26)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            Some(ImageSignature {
                media_type: "image/webp",
                width: le16(bytes, 26)? & 0x3FFF,
                height: le16(bytes, 28)? & 0x3FFF,
            })
        }
        b"VP8L" => {
            if *bytes.get(20)? != 0x2F {
                return None;
            }
            let packed = u32::from_le_bytes([
                *bytes.get(21)?,
                *bytes.get(22)?,
                *bytes.get(23)?,
                *bytes.get(24)?,
            ]);
            Some(ImageSignature {
                media_type: "image/webp",
                width: ((packed & 0x3FFF) + 1) as u64,
                height: (((packed >> 14) & 0x3FFF) + 1) as u64,
            })
        }
        _ => None,
    }
}

fn jpeg_signature(bytes: &[u8]) -> Option<ImageSignature> {
    let mut at = 2usize;
    while at + 3 < bytes.len() {
        if bytes[at] != 0xFF {
            return None;
        }
        let marker = bytes[at + 1];
        // standalone markers carry no payload
        if (0xD0..=0xD9).contains(&marker) || marker == 0x01 {
            at += 2;
            continue;
        }
        let length = be16(bytes, at + 2)? as usize;
        let is_start_of_frame =
            (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if is_start_of_frame {
            return Some(ImageSignature {
                media_type: "image/jpeg",
                height: be16(bytes, at + 5)?,
                width: be16(bytes, at + 7)?,
            });
        }
        if length < 2 {
            return None;
        }
        at += 2 + length;
    }
    None
}

/// Clamps a 1-based line/column request to the decoded document. Columns count
/// Unicode scalars, never bytes, and may sit one past the last scalar.
pub fn clamp_target(text: &str, line: Option<u32>, col: Option<u32>) -> Option<FilePreviewTarget> {
    let line = line?;
    let total = count_lines(text).max(1) as u32;
    let line = line.clamp(1, total);
    let col = col.map(|col| {
        let content = nth_line(text, line as usize - 1);
        let scalars = content.chars().count() as u32;
        col.clamp(1, scalars + 1)
    });
    Some(FilePreviewTarget { line, col })
}

/// The zero-based line `index` under the same universal-newline rule as
/// [`count_lines`]: \r\n, lone \r and lone \n each end one line.
fn nth_line(text: &str, index: usize) -> &str {
    let bytes = text.as_bytes();
    let mut line = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let terminator = match bytes[i] {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => 2,
            b'\r' | b'\n' => 1,
            _ => 0,
        };
        if terminator == 0 {
            i += 1;
            continue;
        }
        if line == index {
            return &text[start..i];
        }
        line += 1;
        i += terminator;
        start = i;
    }
    if line == index {
        &text[start..]
    } else {
        ""
    }
}

/// Primary desktop window label (`"main"`).
pub const PRIMARY_WINDOW_LABEL: &str = "main";
/// Prefix for secondary desktop app windows (`"ws-"`).
pub const SECONDARY_WINDOW_PREFIX: &str = "ws-";

/// True for windows that host the Ferryx shell: `main` or a `ws-` secondary window.
pub fn is_app_window_label(label: &str) -> bool {
    label == PRIMARY_WINDOW_LABEL || label.starts_with(SECONDARY_WINDOW_PREFIX)
}

/// Only desktop app windows (`main` and `ws-<id>` secondary windows) may hold capabilities;
/// child webviews such as the browser pane (`browser-<uuid>`) are refused.
pub fn ensure_trusted_window(label: &str) -> Result<(), IpcError> {
    ensure_trusted_window_with(label, is_app_window_label)
}

/// Variant of [`ensure_trusted_window`] accepting a caller-supplied window-label predicate.
pub fn ensure_trusted_window_with(
    label: &str,
    is_app_window: fn(&str) -> bool,
) -> Result<(), IpcError> {
    if is_app_window(label) {
        return Ok(());
    }
    Err(preview_error(
        FilePreviewErrorReason::PermissionDenied,
        "file preview is only available from the desktop root window",
        Some(json!({ "window": label })),
    ))
}

/// Exact-match origin allowlist for the capability server. No wildcards.
pub fn is_allowed_origin(origin: &str) -> bool {
    ALLOWED_ORIGINS.contains(&origin) || (cfg!(debug_assertions) && DEV_ORIGINS.contains(&origin))
}

/// Turns a session-resolution refusal into the frozen `RemoteUnsupported`
/// reason, leaving every other failure (missing session, IO) untouched.
pub fn map_session_error(error: IpcError) -> IpcError {
    if error.code == IpcErrorCode::Unsupported {
        return preview_error(
            FilePreviewErrorReason::RemoteUnsupported,
            error.message,
            None,
        );
    }
    error
}

// ------------------------------------------------------------ remote streaming source

/// Failure returned while reading or probing a remote preview capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteReadError {
    /// The remote file's size, path, or version changed since open.
    Changed,
    /// Underlying network, SSH, or paired-host error.
    Io(String),
}

pub type RemoteReadFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<u8>, RemoteReadError>> + Send + 'a>,
>;
pub type RemoteProbeFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, RemoteReadError>> + Send + 'a>>;

/// Random-access read-only byte source backed by a paired host or SSH SFTP stream.
pub trait RemotePreviewSource: Send + Sync + 'static {
    /// Reads up to `len` bytes starting at `offset`.
    fn read_range(&self, offset: u64, len: usize) -> RemoteReadFuture<'_>;
    /// Checks whether the remote file changed (size/mtime/version) since open.
    fn has_changed(&self) -> RemoteProbeFuture<'_>;
    /// Releases any underlying remote stream (e.g. SFTP child process) when revoked.
    fn close(&self) {}
}

/// Block size for the bounded per-handle remote LRU cache (256 KiB aligns with paired-host
/// `FILE_READ_CHUNK_MAX_BYTES` and SFTP read chunks).
const REMOTE_CACHE_BLOCK_BYTES: u64 = 256 * 1024;
/// Maximum cached blocks per open remote preview (32 * 256 KiB = 8 MiB ceiling).
const REMOTE_CACHE_MAX_BLOCKS: usize = 32;

struct RemoteBlockCache {
    blocks: HashMap<u64, Arc<[u8]>>,
    order: std::collections::VecDeque<u64>,
}

impl RemoteBlockCache {
    fn new() -> Self {
        Self {
            blocks: HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    fn get(&mut self, index: u64) -> Option<Arc<[u8]>> {
        let block = self.blocks.get(&index).cloned()?;
        if let Some(pos) = self.order.iter().position(|&id| id == index) {
            self.order.remove(pos);
        }
        self.order.push_back(index);
        Some(block)
    }

    fn insert(&mut self, index: u64, data: Arc<[u8]>) {
        if self.blocks.contains_key(&index) {
            if let Some(pos) = self.order.iter().position(|&id| id == index) {
                self.order.remove(pos);
            }
        } else if self.blocks.len() >= REMOTE_CACHE_MAX_BLOCKS {
            if let Some(evict) = self.order.pop_front() {
                self.blocks.remove(&evict);
            }
        }
        self.blocks.insert(index, data);
        self.order.push_back(index);
    }

    fn clear(&mut self) {
        self.blocks.clear();
        self.order.clear();
    }
}

/// Bounded LRU block-caching wrapper over a [`RemotePreviewSource`].
///
/// Coalesces tiny WebView/media `<video preload="metadata">` probes and short seeks into
/// aligned 256 KiB remote reads while keeping memory strictly capped at 8 MiB per handle,
/// deduplicating concurrent misses for the same block, and invalidating on remote changes.
struct CachedRemoteSource {
    inner: Arc<dyn RemotePreviewSource>,
    byte_length: u64,
    cache: Mutex<RemoteBlockCache>,
    in_flight: Mutex<HashMap<u64, Arc<tokio::sync::Notify>>>,
    changed: AtomicBool,
    closed: AtomicBool,
}

struct InFlightGuard<'a> {
    map: &'a Mutex<HashMap<u64, Arc<tokio::sync::Notify>>>,
    block_index: u64,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.map.lock().remove(&self.block_index);
        self.notify.notify_waiters();
    }
}

impl CachedRemoteSource {
    fn new(inner: Arc<dyn RemotePreviewSource>, byte_length: u64, initial_bytes: Vec<u8>) -> Self {
        let mut cache = RemoteBlockCache::new();
        // Seed aligned block 0 (and any further complete blocks) from the open probe so the
        // player's first Range request hits memory with zero extra RTT.
        if !initial_bytes.is_empty() {
            let block_len = REMOTE_CACHE_BLOCK_BYTES as usize;
            let mut offset = 0usize;
            let mut index = 0u64;
            while offset < initial_bytes.len() {
                let end = (offset + block_len).min(initial_bytes.len());
                let expected_full = (byte_length.saturating_sub(index * REMOTE_CACHE_BLOCK_BYTES))
                    .min(REMOTE_CACHE_BLOCK_BYTES) as usize;
                let slice = &initial_bytes[offset..end];
                if slice.len() == expected_full {
                    cache.insert(index, Arc::from(slice));
                }
                offset = end;
                index += 1;
            }
        }
        Self {
            inner,
            byte_length,
            cache: Mutex::new(cache),
            in_flight: Mutex::new(HashMap::new()),
            changed: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }

    fn is_changed(&self) -> bool {
        self.changed.load(Ordering::SeqCst)
    }

    fn mark_changed(&self) {
        self.changed.store(true, Ordering::SeqCst);
        self.cache.lock().clear();
    }

    fn clear_cache(&self) {
        self.cache.lock().clear();
    }

    async fn read_window(&self, offset: u64, want: usize) -> Result<Vec<u8>, RemoteReadError> {
        if self.changed.load(Ordering::SeqCst) {
            return Err(RemoteReadError::Changed);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(RemoteReadError::Io("remote preview source closed".into()));
        }
        if offset >= self.byte_length || want == 0 {
            return Ok(Vec::new());
        }
        let block_index = offset / REMOTE_CACHE_BLOCK_BYTES;
        let block_start = block_index * REMOTE_CACHE_BLOCK_BYTES;
        let in_block = (offset - block_start) as usize;
        let expected_block_len = self
            .byte_length
            .saturating_sub(block_start)
            .min(REMOTE_CACHE_BLOCK_BYTES) as usize;

        let block = loop {
            if self.changed.load(Ordering::SeqCst) {
                return Err(RemoteReadError::Changed);
            }
            if self.closed.load(Ordering::SeqCst) {
                return Err(RemoteReadError::Io("remote preview source closed".into()));
            }
            if let Some(hit) = self.cache.lock().get(block_index) {
                break hit;
            }
            // Singleflight: if another task is already fetching this block, wait for it.
            let waiter = {
                let mut inflight = self.in_flight.lock();
                if let Some(existing) = inflight.get(&block_index) {
                    Some(Arc::clone(existing))
                } else {
                    let notify = Arc::new(tokio::sync::Notify::new());
                    inflight.insert(block_index, Arc::clone(&notify));
                    None
                }
            };
            if let Some(notify) = waiter {
                notify.notified().await;
                continue;
            }
            let notify = {
                self.in_flight
                    .lock()
                    .get(&block_index)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(tokio::sync::Notify::new()))
            };
            let _guard = InFlightGuard {
                map: &self.in_flight,
                block_index,
                notify,
            };

            // Re-check cache after acquiring singleflight slot in case a previous leader just populated it.
            if let Some(hit) = self.cache.lock().get(block_index) {
                break hit;
            }

            // Loop short reads until the full aligned block is filled or the remote file shrinks.
            let mut full = Vec::with_capacity(expected_block_len);
            while full.len() < expected_block_len {
                let remaining = expected_block_len - full.len();
                let fetched = match self
                    .inner
                    .read_range(block_start + full.len() as u64, remaining)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(RemoteReadError::Changed) => {
                        self.mark_changed();
                        return Err(RemoteReadError::Changed);
                    }
                    Err(err) => return Err(err),
                };
                if fetched.is_empty() {
                    self.mark_changed();
                    return Err(RemoteReadError::Changed);
                }
                if fetched.len() > remaining {
                    return Err(RemoteReadError::Io(
                        "remote source returned more bytes than requested".into(),
                    ));
                }
                full.extend_from_slice(&fetched);
            }
            let shared: Arc<[u8]> = Arc::from(full);
            if !self.closed.load(Ordering::SeqCst) && !self.changed.load(Ordering::SeqCst) {
                self.cache.lock().insert(block_index, Arc::clone(&shared));
            }
            break shared;
        };

        if in_block >= block.len() {
            return Ok(Vec::new());
        }
        let take = want.min(block.len() - in_block);
        Ok(block[in_block..in_block + take].to_vec())
    }

    async fn has_changed(&self) -> Result<bool, RemoteReadError> {
        if self.changed.load(Ordering::SeqCst) {
            return Ok(true);
        }
        let changed = self.inner.has_changed().await?;
        if changed {
            self.mark_changed();
        }
        Ok(changed)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cache.lock().clear();
        let waiters: Vec<Arc<tokio::sync::Notify>> =
            self.in_flight.lock().drain().map(|(_, n)| n).collect();
        for notify in waiters {
            notify.notify_waiters();
        }
        self.inner.close();
    }
}

impl Drop for CachedRemoteSource {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cache.lock().clear();
        self.inner.close();
    }
}

// ------------------------------------------------------------ handle registry

enum HandleBacking {
    Local {
        /// Retained read-only descriptor: the identity of the previewed inode.
        file: std::fs::File,
        resolved_path: PathBuf,
        modified: Option<std::time::SystemTime>,
    },
    Remote {
        source: Arc<CachedRemoteSource>,
    },
}

struct HandleRecord {
    backing: HandleBacking,
    byte_length: u64,
    media_type: Option<&'static str>,
    /// Canonical directory a Markdown document may resolve children under.
    parent_dir: Option<PathBuf>,
    /// (device, inode) of the boundary directory captured at open. Unix only;
    /// other platforms fall back to canonical-path containment alone.
    parent_identity: Option<(u64, u64)>,
    revoked: Arc<AtomicBool>,
    /// Media-gate permits of this capability's in-flight bodies. Revoking the
    /// capability drops them at once, so a closed but back-pressured player
    /// (never polled again) cannot pin a global media slot.
    stream_permits: Mutex<HashMap<u64, OwnedSemaphorePermit>>,
    next_stream_id: AtomicU64,
    /// Milliseconds since service start of the last capability request.
    last_access_ms: AtomicU64,
}

#[derive(Default)]
struct WindowSlot {
    main: Option<String>,
    /// Monotonic open generation per window. A late registration whose epoch
    /// is stale is discarded instead of revoking the newer preview.
    epoch: u64,
}

#[derive(Default)]
struct Registry {
    handles: HashMap<String, Arc<HandleRecord>>,
    windows: HashMap<String, WindowSlot>,
    /// Registry-wide open generation. Epochs stay comparable even after an
    /// idle slot is dropped and recreated, so a dropped slot never turns an
    /// in-flight open into a false "superseded".
    last_epoch: u64,
}

impl Registry {
    fn revoke(&mut self, handle: &str) {
        if let Some(record) = self.handles.remove(handle) {
            record.revoked.store(true, Ordering::SeqCst);
            record.stream_permits.lock().clear();
            if let HandleBacking::Remote { ref source, .. } = record.backing {
                source.close();
            }
        }
    }
}

/// One in-flight body's claim on its parked media permit.
struct StreamPermit {
    record: Arc<HandleRecord>,
    id: u64,
}

impl StreamPermit {
    fn park(record: &Arc<HandleRecord>, permit: OwnedSemaphorePermit) -> Self {
        let id = record.next_stream_id.fetch_add(1, Ordering::Relaxed);
        record.stream_permits.lock().insert(id, permit);
        Self {
            record: Arc::clone(record),
            id,
        }
    }
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        self.record.stream_permits.lock().remove(&self.id);
    }
}

/// An opened file plus everything derived from it on the blocking pool or remote probe.
struct OpenedFile {
    backing: HandleBacking,
    display_name: String,
    kind: FilePreviewKind,
    media_type: Option<&'static str>,
    byte_length: u64,
    parent_dir: Option<PathBuf>,
    parent_identity: Option<(u64, u64)>,
    text: Option<String>,
    encoding: Option<FilePreviewEncoding>,
    line_count: Option<usize>,
    target: Option<FilePreviewTarget>,
    resolved_path_display: String,
}

/// Arguments for [`FilePreviewService::open_remote`].
pub struct RemotePreviewOpenRequest {
    pub window_label: String,
    pub owner_id: String,
    pub remote_path: String,
    pub byte_length: u64,
    /// Initial bytes already read from offset 0 during the open probe (may be empty).
    pub initial_bytes: Vec<u8>,
    pub source: Arc<dyn RemotePreviewSource>,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// Arguments for [`FilePreviewService::open`]. `cwd` is the live terminal
/// working directory resolved through
/// [`crate::contract::resolve_local_session_cwd`].
#[derive(Debug, Clone)]
pub struct FilePreviewOpenRequest {
    pub window_label: String,
    /// Tab-scoped owner. Empty keeps the legacy one-slot-per-window behavior.
    pub owner_id: String,
    pub path: String,
    pub cwd: Option<PathBuf>,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

fn slot_key(window_label: &str, owner_id: &str) -> String {
    if owner_id.is_empty() {
        window_label.to_string()
    } else {
        format!("{window_label}\0{owner_id}")
    }
}

fn window_owns_key(window_label: &str, key: &str) -> bool {
    key == window_label
        || key
            .strip_prefix(window_label)
            .is_some_and(|rest| rest.starts_with('\0'))
}

/// Handle registry plus the loopback capability server.
pub struct FilePreviewService {
    registry: Mutex<Registry>,
    origin: String,
    authority: String,
    media_gate: Arc<Semaphore>,
    /// Service-start instant; epoch for last_access_ms TTL stamps.
    started_at: std::time::Instant,
    is_app_window: fn(&str) -> bool,
}

/// Idle time after which an unreferenced capability is revoked.
const HANDLE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// Cadence of the TTL sweep.
const HANDLE_TTL_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

impl FilePreviewService {
    /// Binds a dedicated listener on `127.0.0.1` with an OS-assigned port and
    /// serves capability URLs from it. This is not the remote gateway.
    pub async fn start() -> Result<Arc<Self>, IpcError> {
        Self::start_with_window_check(is_app_window_label).await
    }

    /// Variant of [`Self::start`] accepting a caller-supplied app-window predicate.
    pub async fn start_with_window_check(
        is_app_window: fn(&str) -> bool,
    ) -> Result<Arc<Self>, IpcError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| {
                IpcError::internal(format!("preview listener bind failed: {error}"))
            })?;
        let addr = listener.local_addr().map_err(|error| {
            IpcError::internal(format!("preview listener addr failed: {error}"))
        })?;
        let started_at = std::time::Instant::now();
        let service = Arc::new(Self {
            registry: Mutex::new(Registry::default()),
            origin: format!("http://{addr}"),
            authority: addr.to_string(),
            media_gate: Arc::new(Semaphore::new(limits::MAX_CONCURRENT_MEDIA_REQUESTS)),
            started_at,
            is_app_window,
        });
        // R6: a retained capability expires after HANDLE_TTL without use. The
        // sweeper revokes expired handles so descriptors never outlive their
        // lease, independent of client cleanup.
        let sweeper = Arc::clone(&service);
        ferryx_foundation::task::spawn(async move {
            let mut tick = tokio::time::interval(HANDLE_TTL_CHECK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                sweeper.revoke_expired();
            }
        });
        let router = Router::new()
            .route(
                "/{handle}",
                on(MethodFilter::GET.or(MethodFilter::HEAD), serve_capability),
            )
            .with_state(Arc::clone(&service));
        ferryx_foundation::task::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "file preview capability server stopped");
            }
        });
        Ok(service)
    }

    /// `http://127.0.0.1:<port>` - the capability origin.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Concurrency gate for media bodies (8 in flight, then HTTP 429).
    pub fn media_gate(&self) -> Arc<Semaphore> {
        Arc::clone(&self.media_gate)
    }

    /// Opens a previewable file for a window, replacing and revoking whatever
    /// that window previewed before.
    pub async fn open(
        &self,
        request: FilePreviewOpenRequest,
    ) -> Result<FilePreviewPayload, IpcError> {
        ensure_trusted_window_with(&request.window_label, self.is_app_window)?;
        let FilePreviewOpenRequest {
            window_label,
            owner_id,
            path,
            cwd,
            line,
            col,
        } = request;
        let slot = slot_key(&window_label, &owner_id);
        // R3: take the open epoch BEFORE awaited I/O. If a newer open for the
        // same owner completes first, this registration is stale and must be
        // discarded instead of revoking the newer preview.
        let epoch = self.begin_main_open(&slot);
        let opened = run_blocking(move || open_blocking(&path, cwd.as_deref(), line, col)).await;
        let opened = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let mut registry = self.registry.lock();
                if registry
                    .windows
                    .get(&slot)
                    .is_some_and(|owner| owner.epoch == epoch && owner.main.is_none())
                {
                    registry.windows.remove(&slot);
                }
                return Err(error);
            }
        };
        self.register_main(&slot, opened, epoch)
    }

    /// Opens a remote preview backed by a random-access [`RemotePreviewSource`] (paired host or
    /// SSH SFTP). Video, audio, and PDF stream directly through the loopback HTTP Range server
    /// with no whole-file size limit; images enforce the 32 MiB / 40 MP bounds before serving;
    /// text/markdown/HTML enforce the 2 MiB / 50k-line bounds without downloading oversize files.
    pub async fn open_remote(
        &self,
        request: RemotePreviewOpenRequest,
    ) -> Result<FilePreviewPayload, IpcError> {
        ensure_trusted_window_with(&request.window_label, self.is_app_window)?;
        let RemotePreviewOpenRequest {
            window_label,
            owner_id,
            remote_path,
            byte_length,
            initial_bytes,
            source,
            line,
            col,
        } = request;
        let slot = slot_key(&window_label, &owner_id);
        let epoch = self.begin_main_open(&slot);

        let opened =
            open_remote_source(remote_path, byte_length, initial_bytes, source, line, col).await;
        let opened = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let mut registry = self.registry.lock();
                if registry
                    .windows
                    .get(&slot)
                    .is_some_and(|owner| owner.epoch == epoch && owner.main.is_none())
                {
                    registry.windows.remove(&slot);
                }
                return Err(error);
            }
        };
        self.register_main(&slot, opened, epoch)
    }

    /// Markdown document link: an explicit preview request for another document
    /// under the same parent boundary. The navigated document becomes the
    /// window's main handle and revokes the previous one.
    pub async fn open_child_document(
        &self,
        window_label: &str,
        parent_handle: &str,
        relative_path: &str,
    ) -> Result<FilePreviewPayload, IpcError> {
        ensure_trusted_window_with(window_label, self.is_app_window)?;
        let slot = self.parent_slot_key(window_label, parent_handle)?;
        let boundary = self.markdown_parent_dir(window_label, parent_handle)?;
        let epoch = self.begin_main_open(&slot);
        let relative = relative_path.to_string();
        let boundary_for_io = boundary.clone();
        let opened = run_blocking(move || {
            let path = resolve_contained_child(&boundary_for_io, &relative)?;
            let opened = open_blocking_path(&path, None, None)?;
            if !matches!(
                opened.kind,
                FilePreviewKind::Markdown | FilePreviewKind::Text
            ) {
                return Err(preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "markdown document links must target a text or markdown document",
                    Some(json!({ "displayName": opened.display_name })),
                ));
            }
            Ok(opened)
        })
        .await?;
        if !boundary_identity_holds_after_io(&boundary) {
            return Err(outside_boundary(relative_path));
        }
        self.register_main(&slot, opened, epoch)
    }

    /// An image, stylesheet, font, script or media file the open document references, or
    /// references through its stylesheets (`chain`). The document is parsed here, so the
    /// webview cannot name a file the document does not.
    pub async fn open_asset(
        &self,
        window_label: &str,
        parent_handle: &str,
        chain: Vec<String>,
    ) -> Result<AssetBody, IpcError> {
        ensure_trusted_window_with(window_label, self.is_app_window)?;
        self.parent_slot_key(window_label, parent_handle)?;
        let (document, identity) = {
            let registry = self.registry.lock();
            let record = registry.handles.get(parent_handle).ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                )
            })?;
            match &record.backing {
                HandleBacking::Local { resolved_path, .. } => {
                    (resolved_path.clone(), record.parent_identity)
                }
                HandleBacking::Remote { .. } => {
                    return Err(preview_error(
                        FilePreviewErrorReason::PermissionDenied,
                        "remote document assets are not read from local disk",
                        None,
                    ));
                }
            }
        };
        run_blocking(move || {
            let dir = document
                .parent()
                .ok_or_else(|| outside_boundary("asset"))?
                .to_path_buf();
            let boundary = ChildBoundary {
                dir: dir.clone(),
                identity,
            };
            if !boundary_identity_holds_after_io(&boundary) {
                return Err(outside_boundary("asset"));
            }
            resolve_asset_chain(&document, &dir, true, &chain)
                .and_then(|asset| read_asset(&asset))
                .map_err(|error| {
                    let reason = match error {
                        AssetError::Missing => FilePreviewErrorReason::MissingFile,
                        AssetError::TooLarge => FilePreviewErrorReason::TooLarge,
                        AssetError::Type | AssetError::Cycle => {
                            FilePreviewErrorReason::UnsupportedFormat
                        }
                        AssetError::Unreferenced | AssetError::Outside | AssetError::Sensitive => {
                            FilePreviewErrorReason::PermissionDenied
                        }
                    };
                    preview_error(reason, "this document asset cannot be shown", None)
                })
        })
        .await
    }

    /// Revokes one handle owned by `window_label`. Idempotent, and a window can
    /// never revoke another window's capability.
    pub fn close(&self, window_label: &str, handle: &str) {
        let mut registry = self.registry.lock();
        let Some(key) = registry.windows.iter().find_map(|(key, slot)| {
            if !window_owns_key(window_label, key) {
                return None;
            }
            if slot.main.as_deref() == Some(handle) {
                Some(key.clone())
            } else {
                None
            }
        }) else {
            return;
        };
        let Some(slot) = registry.windows.get_mut(&key) else {
            return;
        };
        if slot.main.as_deref() == Some(handle) {
            registry.windows.remove(&key);
            registry.revoke(handle);
        }
    }

    /// Revokes every capability a window owns (close or window destruction).
    /// Never terminates a daemon session.
    pub fn close_window(&self, window_label: &str) {
        let mut registry = self.registry.lock();
        let keys: Vec<String> = registry
            .windows
            .keys()
            .filter(|key| window_owns_key(window_label, key))
            .cloned()
            .collect();
        for key in keys {
            let Some(slot) = registry.windows.remove(&key) else {
                continue;
            };
            if let Some(handle) = slot.main {
                registry.revoke(&handle);
            }
        }
    }

    /// Evaluates whether the underlying file has changed on disk since it was opened.
    pub async fn changed(&self, window_label: &str, handle: &str) -> Result<bool, IpcError> {
        ensure_trusted_window_with(window_label, self.is_app_window)?;
        enum ProbeTarget {
            Local {
                path: PathBuf,
                byte_length: u64,
                modified: Option<SystemTime>,
            },
            Remote(Arc<CachedRemoteSource>),
        }
        let target = {
            let registry = self.registry.lock();
            let is_owned = registry.windows.iter().any(|(key, slot)| {
                window_owns_key(window_label, key) && slot.main.as_deref() == Some(handle)
            });
            let record = registry.handles.get(handle);
            match (is_owned, record) {
                (true, Some(record)) if !record.revoked.load(Ordering::SeqCst) => {
                    // R6: a text or Markdown tab never fetches its capability URL,
                    // so the change poll is what keeps an on-screen preview leased.
                    record.last_access_ms.store(
                        self.started_at.elapsed().as_millis() as u64,
                        Ordering::Relaxed,
                    );
                    match &record.backing {
                        HandleBacking::Local {
                            resolved_path,
                            modified,
                            ..
                        } => ProbeTarget::Local {
                            path: resolved_path.clone(),
                            byte_length: record.byte_length,
                            modified: *modified,
                        },
                        HandleBacking::Remote { source, .. } => {
                            ProbeTarget::Remote(Arc::clone(source))
                        }
                    }
                }
                _ => {
                    return Err(preview_error(
                        FilePreviewErrorReason::ExpiredHandle,
                        "preview handle is unknown or has been revoked",
                        None,
                    ));
                }
            }
        };

        match target {
            ProbeTarget::Local {
                path,
                byte_length,
                modified,
            } => run_blocking(move || Ok(file_changed_since(&path, byte_length, modified))).await,
            ProbeTarget::Remote(source) => match source.has_changed().await {
                Ok(changed) => Ok(changed),
                Err(RemoteReadError::Changed) => Ok(true),
                Err(RemoteReadError::Io(_)) => Ok(false),
            },
        }
    }

    /// Reads the raw bytes and media type of an active image preview capability for clipboard copy.
    pub async fn read_image_bytes(
        &self,
        window_label: &str,
        handle: &str,
    ) -> Result<(Vec<u8>, &'static str), IpcError> {
        ensure_trusted_window_with(window_label, self.is_app_window)?;
        self.parent_slot_key(window_label, handle)?;
        enum ImageReadBacking {
            Local(std::fs::File),
            Remote(Arc<CachedRemoteSource>),
        }
        let (backing, media_type, byte_length, revoked) = {
            let registry = self.registry.lock();
            let record = registry.handles.get(handle).ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                )
            })?;
            if record.revoked.load(Ordering::SeqCst) {
                return Err(preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                ));
            }
            let media_type = record.media_type.ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this preview handle does not hold an image",
                    None,
                )
            })?;
            if !media_type.starts_with("image/") {
                return Err(preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this preview handle does not hold an image",
                    None,
                ));
            }
            if record.byte_length > limits::IMAGE_MAX_BYTES {
                return Err(too_large(
                    "image",
                    record.byte_length,
                    limits::IMAGE_MAX_BYTES,
                ));
            }
            record.last_access_ms.store(
                self.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            let backing = match &record.backing {
                HandleBacking::Local { file, .. } => {
                    ImageReadBacking::Local(file.try_clone().map_err(|e| {
                        IpcError::new(
                            IpcErrorCode::IoError,
                            format!("Could not read preview image handle: {e}"),
                        )
                    })?)
                }
                HandleBacking::Remote { source } => ImageReadBacking::Remote(Arc::clone(source)),
            };
            (
                backing,
                media_type,
                record.byte_length,
                Arc::clone(&record.revoked),
            )
        };

        let limit = limits::IMAGE_MAX_BYTES;
        let bytes = match backing {
            ImageReadBacking::Local(cloned) => {
                run_blocking(move || {
                    let mut buf = Vec::with_capacity(byte_length.min(limit) as usize);
                    let mut chunk = vec![0u8; 64 * 1024];
                    let mut offset = 0u64;
                    while offset <= limit {
                        if revoked.load(Ordering::SeqCst) {
                            return Err(preview_error(
                                FilePreviewErrorReason::ExpiredHandle,
                                "preview handle has been revoked",
                                None,
                            ));
                        }
                        let remaining = (limit + 1 - offset).min(chunk.len() as u64) as usize;
                        let n = read_at(&cloned, &mut chunk[..remaining], offset).map_err(|e| {
                            IpcError::new(
                                IpcErrorCode::IoError,
                                format!("Could not read preview image bytes: {e}"),
                            )
                        })?;
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        offset = offset.saturating_add(n as u64);
                        if buf.len() as u64 > limit {
                            return Err(too_large("image", buf.len() as u64, limit));
                        }
                    }
                    Ok(buf)
                })
                .await?
            }
            ImageReadBacking::Remote(source) => {
                let mut buf = Vec::with_capacity(byte_length.min(limit) as usize);
                let mut offset = 0u64;
                while offset < byte_length && (buf.len() as u64) <= limit {
                    if revoked.load(Ordering::SeqCst) {
                        return Err(preview_error(
                            FilePreviewErrorReason::ExpiredHandle,
                            "preview handle has been revoked",
                            None,
                        ));
                    }
                    let want = (byte_length - offset).min(256 * 1024) as usize;
                    let chunk =
                        source
                            .read_window(offset, want)
                            .await
                            .map_err(|err| match err {
                                RemoteReadError::Changed => preview_error(
                                    FilePreviewErrorReason::FileChanged,
                                    "The remote image changed while it was being copied.",
                                    None,
                                ),
                                RemoteReadError::Io(msg) => {
                                    IpcError::new(IpcErrorCode::IoError, msg)
                                }
                            })?;
                    if chunk.is_empty() {
                        break;
                    }
                    offset = offset.saturating_add(chunk.len() as u64);
                    buf.extend_from_slice(&chunk);
                    if buf.len() as u64 > limit {
                        return Err(too_large("image", buf.len() as u64, limit));
                    }
                }
                buf
            }
        };
        Ok((bytes, media_type))
    }

    /// Verifies that `window_label` owns an active preview `handle` and returns its cached
    /// document path and UTF-8 text so remote Markdown/HTML asset loads can check that the
    /// open document actually references the requested relative asset.
    pub async fn read_document_for_remote_asset(
        &self,
        window_label: &str,
        handle: &str,
    ) -> Result<(Option<PathBuf>, String), IpcError> {
        ensure_trusted_window_with(window_label, self.is_app_window)?;
        self.parent_slot_key(window_label, handle)?;
        enum DocReadBacking {
            Local(std::fs::File, PathBuf),
            Remote(Arc<CachedRemoteSource>, u64),
        }
        let (backing, revoked) = {
            let registry = self.registry.lock();
            let record = registry.handles.get(handle).ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                )
            })?;
            if record.revoked.load(Ordering::SeqCst) {
                return Err(preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                ));
            }
            record.last_access_ms.store(
                self.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            let backing = match &record.backing {
                HandleBacking::Local {
                    file,
                    resolved_path,
                    ..
                } => DocReadBacking::Local(
                    file.try_clone().map_err(|e| {
                        IpcError::new(
                            IpcErrorCode::IoError,
                            format!("Could not read preview document handle: {e}"),
                        )
                    })?,
                    resolved_path.clone(),
                ),
                HandleBacking::Remote { source } => {
                    DocReadBacking::Remote(Arc::clone(source), record.byte_length)
                }
            };
            (backing, Arc::clone(&record.revoked))
        };

        let limit = ferryx_foundation::preview_assets::MAX_DOCUMENT_BYTES;
        match backing {
            DocReadBacking::Local(cloned, resolved_path) => {
                let text = run_blocking(move || {
                    let mut buf = Vec::new();
                    let mut chunk = vec![0u8; 64 * 1024];
                    let mut offset = 0u64;
                    while offset <= limit {
                        if revoked.load(Ordering::SeqCst) {
                            return Err(preview_error(
                                FilePreviewErrorReason::ExpiredHandle,
                                "preview handle has been revoked",
                                None,
                            ));
                        }
                        let remaining = (limit + 1 - offset).min(chunk.len() as u64) as usize;
                        let n = read_at(&cloned, &mut chunk[..remaining], offset).map_err(|e| {
                            IpcError::new(
                                IpcErrorCode::IoError,
                                format!("Could not read preview document bytes: {e}"),
                            )
                        })?;
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        offset = offset.saturating_add(n as u64);
                        if buf.len() as u64 > limit {
                            return Err(preview_error(
                                FilePreviewErrorReason::TooLarge,
                                "preview document exceeds inline asset reference limit",
                                None,
                            ));
                        }
                    }
                    Ok(String::from_utf8_lossy(&buf).into_owned())
                })
                .await?;
                Ok((Some(resolved_path), text))
            }
            DocReadBacking::Remote(source, byte_length) => {
                if byte_length > limit {
                    return Err(preview_error(
                        FilePreviewErrorReason::TooLarge,
                        "preview document exceeds inline asset reference limit",
                        None,
                    ));
                }
                let mut buf = Vec::with_capacity(byte_length as usize);
                let mut offset = 0u64;
                while offset < byte_length {
                    if revoked.load(Ordering::SeqCst) {
                        return Err(preview_error(
                            FilePreviewErrorReason::ExpiredHandle,
                            "preview handle has been revoked",
                            None,
                        ));
                    }
                    let want = (byte_length - offset).min(256 * 1024) as usize;
                    let chunk =
                        source
                            .read_window(offset, want)
                            .await
                            .map_err(|err| match err {
                                RemoteReadError::Changed => preview_error(
                                    FilePreviewErrorReason::FileChanged,
                                    "The remote document changed while loading its asset.",
                                    None,
                                ),
                                RemoteReadError::Io(msg) => {
                                    IpcError::new(IpcErrorCode::IoError, msg)
                                }
                            })?;
                    if chunk.is_empty() {
                        break;
                    }
                    offset = offset.saturating_add(chunk.len() as u64);
                    buf.extend_from_slice(&chunk);
                }
                Ok((None, String::from_utf8_lossy(&buf).into_owned()))
            }
        }
    }

    fn parent_slot_key(&self, window_label: &str, parent_handle: &str) -> Result<String, IpcError> {
        let registry = self.registry.lock();
        registry
            .windows
            .iter()
            .find_map(|(key, slot)| {
                if window_owns_key(window_label, key) && slot.main.as_deref() == Some(parent_handle)
                {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::ExpiredHandle,
                    "preview handle is unknown or has been revoked",
                    None,
                )
            })
    }

    fn markdown_parent_dir(
        &self,
        window_label: &str,
        parent_handle: &str,
    ) -> Result<ChildBoundary, IpcError> {
        let registry = self.registry.lock();
        let is_current_main = registry.windows.iter().any(|(key, slot)| {
            window_owns_key(window_label, key) && slot.main.as_deref() == Some(parent_handle)
        });
        let record = registry.handles.get(parent_handle);
        match (is_current_main, record) {
            (true, Some(record)) => {
                let dir = record.parent_dir.clone().ok_or_else(|| {
                    preview_error(
                        FilePreviewErrorReason::PermissionDenied,
                        "this preview does not own a document boundary",
                        None,
                    )
                })?;
                // R5: the boundary carries the retained identity of the
                // document directory, not just a mutable path.
                Ok(ChildBoundary {
                    dir,
                    identity: record.parent_identity,
                })
            }
            _ => Err(preview_error(
                FilePreviewErrorReason::ExpiredHandle,
                "preview handle is unknown or has been revoked",
                None,
            )),
        }
    }

    fn begin_main_open(&self, window_label: &str) -> u64 {
        let mut registry = self.registry.lock();
        registry.last_epoch += 1;
        let epoch = registry.last_epoch;
        let slot = registry
            .windows
            .entry(window_label.to_string())
            .or_default();
        slot.epoch = epoch;
        epoch
    }

    fn register_main(
        &self,
        window_label: &str,
        opened: OpenedFile,
        epoch: u64,
    ) -> Result<FilePreviewPayload, IpcError> {
        let handle = new_handle();
        let media_url = opened
            .media_type
            .map(|_| format!("{}/{handle}", self.origin));
        let payload = FilePreviewPayload {
            handle: handle.clone(),
            display_name: opened.display_name.clone(),
            kind: opened.kind,
            byte_length: opened.byte_length,
            encoding: opened.encoding,
            media_type: opened.media_type.map(str::to_string),
            media_url,
            text: opened.text.clone(),
            line_count: opened.line_count,
            target: opened.target,
            resolved_path: Some(opened.resolved_path_display.clone()),
        };

        let mut registry = self.registry.lock();
        let previous = registry
            .windows
            .entry(window_label.to_string())
            .or_default();
        if previous.epoch > epoch {
            // R3: a newer open already owns this window; drop the stale
            // descriptor instead of revoking the newer preview.
            drop(opened);
            return Err(preview_error(
                FilePreviewErrorReason::ExpiredHandle,
                "this preview request was superseded by a newer one",
                None,
            ));
        }
        previous.epoch = epoch;
        let stale_main = previous.main.take();
        previous.main = Some(handle.clone());
        if let Some(stale) = stale_main {
            registry.revoke(&stale);
        }
        registry
            .handles
            .insert(handle, record_of(opened, self.started_at));
        Ok(payload)
    }

    /// R6: revokes capabilities whose lease expired without any request.
    fn revoke_expired(&self) {
        self.revoke_expired_at(self.started_at.elapsed().as_millis() as u64);
    }

    /// Selects and revokes under one lock, so a lease renewed between the two
    /// steps is never revoked.
    fn revoke_expired_at(&self, now_ms: u64) {
        let ttl_ms = HANDLE_TTL.as_millis() as u64;
        let mut registry = self.registry.lock();
        let expired: Vec<String> = registry
            .handles
            .iter()
            .filter(|(_, record)| {
                now_ms.saturating_sub(record.last_access_ms.load(Ordering::Relaxed)) > ttl_ms
            })
            .map(|(handle, _)| handle.clone())
            .collect();
        for handle in expired {
            for slot in registry.windows.values_mut() {
                if slot.main.as_deref() == Some(handle.as_str()) {
                    slot.main = None;
                }
            }
            registry.revoke(&handle);
        }
    }
}

fn record_of(opened: OpenedFile, started_at: std::time::Instant) -> Arc<HandleRecord> {
    Arc::new(HandleRecord {
        backing: opened.backing,
        byte_length: opened.byte_length,
        media_type: opened.media_type,
        parent_dir: opened.parent_dir,
        parent_identity: opened.parent_identity,
        revoked: Arc::new(AtomicBool::new(false)),
        stream_permits: Mutex::new(HashMap::new()),
        next_stream_id: AtomicU64::new(0),
        last_access_ms: AtomicU64::new(started_at.elapsed().as_millis() as u64),
    })
}

/// (device, inode) of a path, when the platform exposes handle identity.
fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    path_identity(path)
}

fn path_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The retained identity of a Markdown document's parent directory.
#[derive(Clone)]
struct ChildBoundary {
    dir: PathBuf,
    identity: Option<(u64, u64)>,
}

/// Re-checks the boundary directory identity after awaited I/O. This closes
/// the rename+symlink swap window that path-only containment leaves open.
fn boundary_identity_holds_after_io(boundary: &ChildBoundary) -> bool {
    match boundary.identity {
        // Non-Unix platforms keep canonical-path containment only.
        None => true,
        Some(expected) => path_identity(&boundary.dir) == Some(expected),
    }
}
/// 256 bits of OS randomness, lowercase hex. Carries no path information.
fn new_handle() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// --------------------------------------------------------------- open (blocking)

fn io_failure(error: &std::io::Error, path: &Path) -> IpcError {
    let reason = io_failure_reason(error);
    let fda_required = cfg!(target_os = "macos")
        && full_disk_access_required(error, path, crate::file_link::home_dir().as_deref());
    preview_error(
        reason,
        format!("cannot open this file ({error})"),
        Some(json!({
            "displayName": path.file_name().map(|name| name.to_string_lossy().into_owned()),
            "fullDiskAccessRequired": fda_required,
        })),
    )
}

/// Home-relative folders macOS guards with TCC. A read refused there with
/// EPERM is a privacy denial that Full Disk Access lifts, not a mode-bit
/// problem; mode-bit refusals surface as EACCES instead.
const TCC_PROTECTED_HOME_DIRS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Library/Mobile Documents",
    "Library/Mail",
    "Library/Messages",
    "Library/Safari",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Application Support/com.apple.TCC",
];

/// True when `error` is EPERM for a path under a TCC-protected folder, so the
/// UI can offer the Full Disk Access settings instead of a bare refusal.
pub fn full_disk_access_required(error: &std::io::Error, path: &Path, home: Option<&Path>) -> bool {
    error.raw_os_error() == Some(libc::EPERM) && is_tcc_protected_path(path, home)
}

pub fn is_tcc_protected_path(path: &Path, home: Option<&Path>) -> bool {
    if path.starts_with("/Volumes") {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    TCC_PROTECTED_HOME_DIRS
        .iter()
        .any(|dir| path.starts_with(home.join(dir)))
}

/// Resolves a terminal token against the live cwd, canonicalizes when possible,
/// and reports whether the target exists and whether it is a directory.
pub fn resolve_preview_target(
    token: &str,
    cwd: Option<&Path>,
    home: Option<PathBuf>,
) -> FilePreviewResolved {
    let Ok(sanitized) = crate::file_link::sanitize_path_token(token) else {
        return FilePreviewResolved {
            resolved_path: token.to_string(),
            exists: false,
            is_directory: false,
        };
    };
    if crate::file_link::reject_remote_path_spec(sanitized).is_err() {
        return FilePreviewResolved {
            resolved_path: sanitized.to_string(),
            exists: false,
            is_directory: false,
        };
    }
    let cwd_str = cwd.map(|c| c.to_string_lossy().into_owned());
    let resolved = crate::file_link::resolve_file_link(sanitized, cwd_str.as_deref(), home);
    let canonical = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
    let metadata = std::fs::metadata(&canonical).ok();
    let exists = metadata.is_some();
    let is_directory = metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false);

    FilePreviewResolved {
        resolved_path: canonical.to_string_lossy().into_owned(),
        exists,
        is_directory,
    }
}

/// Resolves a terminal token against the live cwd, then opens it.
fn open_blocking(
    token: &str,
    cwd: Option<&Path>,
    line: Option<u32>,
    col: Option<u32>,
) -> Result<OpenedFile, IpcError> {
    let token = crate::file_link::sanitize_path_token(token)?;
    crate::file_link::reject_remote_path_spec(token).map_err(map_session_error)?;
    let cwd = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
    let resolved =
        crate::file_link::resolve_file_link(token, cwd.as_deref(), crate::file_link::home_dir());
    // Without a session cwd a relative token (or `~user`) would resolve against
    // the GUI process's own working directory.
    if !resolved.has_root() {
        return Err(preview_error(
            FilePreviewErrorReason::MissingFile,
            "The terminal's current directory could not be read. Use an absolute file path.",
            None,
        ));
    }
    open_blocking_path(&resolved, line, col)
}

/// True when `path` can only be resolved against a terminal's cwd: anything
/// but an absolute path or a home-rooted (`~`, `~/`) one, judged on the
/// cleaned token exactly as `open_blocking` will see it.
pub fn needs_session_cwd(path: &str) -> bool {
    let token = crate::file_link::sanitize_path_token(path).unwrap_or(path);
    !(crate::file_link::is_absolute_token(token)
        || token == "~"
        || token.starts_with("~/")
        || token.starts_with("~\\"))
}

/// ENOTDIR (`file.txt/x`) and an invalid name mean "no such file", not a
/// permission problem.
fn io_failure_reason(error: &std::io::Error) -> FilePreviewErrorReason {
    match error.kind() {
        std::io::ErrorKind::NotFound
        | std::io::ErrorKind::NotADirectory
        | std::io::ErrorKind::InvalidFilename => FilePreviewErrorReason::MissingFile,
        _ => FilePreviewErrorReason::PermissionDenied,
    }
}

/// `std::fs::canonicalize` on Windows returns verbatim `\\?\` paths: the UI
/// would show them, and a `/`-separated Markdown reference joined onto one is
/// taken literally. The plain form names the same file.
fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_verbatim_prefix)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Opens read-only without ever waiting: a FIFO swapped in after the type
/// check would otherwise block a pool thread until a writer appears.
fn open_read_only(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// After the open, `canonical` must still resolve to itself and name the very
/// file the descriptor holds. A symlink swapped in between resolution and
/// open (to escape a Markdown boundary, say) fails here instead of being served.
fn descriptor_still_at(file: &std::fs::File, canonical: &Path) -> bool {
    if canonical_path(canonical).ok().as_deref() != Some(canonical) {
        return false;
    }
    #[cfg(unix)]
    {
        match (file.metadata(), std::fs::metadata(canonical)) {
            (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        true
    }
}

/// Canonicalizes once, verifies a regular file, retains the descriptor and
/// applies the per-kind bounds. Symlinks are resolved exactly here.
fn open_blocking_path(
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> Result<OpenedFile, IpcError> {
    let canonical = canonical_path(path).map_err(|error| io_failure(&error, path))?;
    let display_name = canonical
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Check the type BEFORE opening: opening a FIFO read-only would block.
    let metadata = std::fs::metadata(&canonical).map_err(|error| io_failure(&error, &canonical))?;
    if !metadata.is_file() {
        return Err(not_regular_file(&display_name));
    }
    let mut file = open_read_only(&canonical).map_err(|error| io_failure(&error, &canonical))?;
    // Re-check through the descriptor itself, so a swap between stat and open
    // cannot hand us a device or directory.
    let metadata = file
        .metadata()
        .map_err(|error| io_failure(&error, &canonical))?;
    if !metadata.is_file() {
        return Err(not_regular_file(&display_name));
    }
    if !descriptor_still_at(&file, &canonical) {
        return Err(preview_error(
            FilePreviewErrorReason::PermissionDenied,
            "the file was replaced while it was being opened",
            Some(json!({ "displayName": display_name })),
        ));
    }
    let byte_length = metadata.len();
    let modified = metadata.modified().ok();
    let resolved_path = canonical.clone();

    let mut kind = classify_extension(&display_name).ok_or_else(|| {
        preview_error(
            FilePreviewErrorReason::UnsupportedFormat,
            "this file format cannot be previewed",
            Some(json!({ "displayName": display_name })),
        )
    })?;

    if !is_explicit_classify_extension(&display_name) {
        let probe_len = byte_length.min(limits::IMAGE_HEADER_PROBE as u64) as usize;
        let mut probe_buf = vec![0u8; probe_len];
        let mut filled = 0usize;
        while filled < probe_len {
            let read = file
                .read(&mut probe_buf[filled..])
                .map_err(|error| io_failure(&error, &canonical))?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        probe_buf.truncate(filled);
        file.seek(SeekFrom::Start(0))
            .map_err(|error| io_failure(&error, &canonical))?;

        if is_binary_plist(&probe_buf) {
            return Err(preview_error(
                FilePreviewErrorReason::UnsupportedFormat,
                "this file format cannot be previewed",
                Some(json!({ "displayName": display_name })),
            ));
        }

        if let Some(sniffed) = sniff_kind(&probe_buf) {
            kind = sniffed;
        }
    }

    match kind {
        FilePreviewKind::Text | FilePreviewKind::Markdown | FilePreviewKind::Html => {
            if byte_length > limits::TEXT_MAX_BYTES {
                return Err(too_large(
                    &display_name,
                    byte_length,
                    limits::TEXT_MAX_BYTES,
                ));
            }
            // R7: the read itself is capped at the ceiling plus one byte, so a
            // file that GROWS between the stat above and this read can never
            // drive an unbounded allocation. The surplus byte proves overflow.
            let mut bytes = Vec::with_capacity(byte_length as usize);
            let mut limited = (&mut file).take(limits::TEXT_MAX_BYTES + 1);
            limited
                .read_to_end(&mut bytes)
                .map_err(|error| io_failure(&error, &canonical))?;
            if bytes.len() as u64 > limits::TEXT_MAX_BYTES {
                return Err(too_large(
                    &display_name,
                    bytes.len() as u64,
                    limits::TEXT_MAX_BYTES,
                ));
            }
            if is_binary_plist(&bytes) {
                return Err(preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this file format cannot be previewed",
                    Some(json!({ "displayName": display_name })),
                ));
            }
            let (text, encoding) = decode_text(&bytes).ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::UnsupportedEncoding,
                    "this file is not UTF-8 or BOM-tagged UTF-16 text",
                    Some(json!({ "displayName": display_name })),
                )
            })?;
            let line_count = count_lines(&text);
            if line_count > limits::MAX_RENDERED_LINES {
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this document has too many lines to render",
                    Some(json!({
                        "displayName": display_name,
                        "lineCount": line_count,
                        "limit": limits::MAX_RENDERED_LINES,
                    })),
                ));
            }
            let target = clamp_target(&text, line, col);
            let resolved_path_display = resolved_path.to_string_lossy().into_owned();
            Ok(OpenedFile {
                backing: HandleBacking::Local {
                    file,
                    resolved_path,
                    modified,
                },
                display_name,
                kind,
                media_type: None,
                byte_length,
                // Only a Markdown document owns a child boundary; plain text and
                // HTML never resolve relative references.
                parent_dir: match kind {
                    FilePreviewKind::Markdown => canonical.parent().map(Path::to_path_buf),
                    _ => None,
                },
                // R5: retain the boundary directory's (dev, inode) identity
                // so later child resolution can detect a swapped path.
                parent_identity: canonical.parent().and_then(directory_identity),
                text: Some(text),
                encoding: Some(encoding),
                line_count: Some(line_count),
                target,
                resolved_path_display,
            })
        }
        FilePreviewKind::Image => {
            if byte_length > limits::IMAGE_MAX_BYTES {
                return Err(too_large(
                    &display_name,
                    byte_length,
                    limits::IMAGE_MAX_BYTES,
                ));
            }
            // R12: probe up to IMAGE_HEADER_PROBE bytes with a full read
            // loop, so a JPEG whose SOF marker sits behind large EXIF/ICC
            // segments is still measured. The probe stays bounded.
            let probe_len = byte_length.min(limits::IMAGE_HEADER_PROBE as u64) as usize;
            let mut header = vec![0u8; probe_len];
            let mut filled = 0usize;
            while filled < probe_len {
                let read = file
                    .read(&mut header[filled..])
                    .map_err(|error| io_failure(&error, &canonical))?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            header.truncate(filled);
            let signature = image_signature(&header).ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this image format is not supported",
                    Some(json!({ "displayName": display_name })),
                )
            })?;
            // R12: width and height are bounded per axis as well as by the
            // total pixel product.
            if signature.width > limits::IMAGE_MAX_AXIS as u64
                || signature.height > limits::IMAGE_MAX_AXIS as u64
            {
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this image exceeds the supported per-axis pixel bound",
                    Some(json!({
                        "displayName": display_name,
                        "width": signature.width,
                        "height": signature.height,
                        "limit": limits::IMAGE_MAX_AXIS,
                    })),
                ));
            }
            let pixels = signature.width.saturating_mul(signature.height);
            if pixels > limits::IMAGE_MAX_PIXELS {
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this image exceeds the supported pixel budget",
                    Some(json!({
                        "displayName": display_name,
                        "width": signature.width,
                        "height": signature.height,
                        "limit": limits::IMAGE_MAX_PIXELS,
                    })),
                ));
            }
            let resolved_path_display = resolved_path.to_string_lossy().into_owned();
            Ok(OpenedFile {
                backing: HandleBacking::Local {
                    file,
                    resolved_path,
                    modified,
                },
                display_name,
                kind,
                media_type: Some(signature.media_type),
                byte_length,
                parent_dir: None,
                parent_identity: None,
                text: None,
                encoding: None,
                line_count: None,
                target: None,
                resolved_path_display,
            })
        }
        FilePreviewKind::Video | FilePreviewKind::Audio | FilePreviewKind::Pdf => {
            let media_type = match kind {
                FilePreviewKind::Video => video_media_type(&display_name),
                FilePreviewKind::Audio => audio_media_type(&display_name),
                FilePreviewKind::Pdf => Some("application/pdf"),
                _ => None,
            }
            .ok_or_else(|| {
                preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this media container is not supported",
                    Some(json!({ "displayName": display_name })),
                )
            })?;
            let resolved_path_display = resolved_path.to_string_lossy().into_owned();
            Ok(OpenedFile {
                backing: HandleBacking::Local {
                    file,
                    resolved_path,
                    modified,
                },
                display_name,
                kind,
                media_type: Some(media_type),
                byte_length,
                parent_dir: None,
                parent_identity: None,
                text: None,
                encoding: None,
                line_count: None,
                target: None,
                resolved_path_display,
            })
        }
    }
}

/// Classifies, validates, and prepares a remote preview source with the exact same per-kind
/// bounds as [`open_blocking_path`]: unbounded Range streaming for video/audio/PDF, 32 MiB / 40 MP
/// for images, and 2 MiB / 50k lines for text/Markdown/HTML.
async fn open_remote_source(
    remote_path: String,
    byte_length: u64,
    initial_bytes: Vec<u8>,
    source: Arc<dyn RemotePreviewSource>,
    line: Option<u32>,
    col: Option<u32>,
) -> Result<OpenedFile, IpcError> {
    let display_name = remote_path
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(remote_path.as_str())
        .to_string();

    let mut kind = match classify_extension(&display_name) {
        Some(k) => k,
        None => {
            source.close();
            return Err(preview_error(
                FilePreviewErrorReason::UnsupportedFormat,
                "this file format cannot be previewed",
                Some(json!({ "displayName": display_name, "byteLength": byte_length })),
            ));
        }
    };
    let mut sniffed_media_type: Option<&'static str> = None;

    let cached = Arc::new(CachedRemoteSource::new(source, byte_length, initial_bytes));

    let read_prefix = |cached: &Arc<CachedRemoteSource>, want: usize| {
        let cached = Arc::clone(cached);
        let name = display_name.clone();
        async move {
            let need = byte_length.min(want as u64) as usize;
            let mut buf = Vec::with_capacity(need);
            let mut offset = 0u64;
            while buf.len() < need {
                let chunk = cached
                    .read_window(offset, need - buf.len())
                    .await
                    .map_err(|err| match err {
                        RemoteReadError::Changed => preview_error(
                            FilePreviewErrorReason::FileChanged,
                            "the remote file changed while it was being opened",
                            Some(json!({ "displayName": name })),
                        ),
                        RemoteReadError::Io(msg) => IpcError::new(IpcErrorCode::IoError, msg),
                    })?;
                if chunk.is_empty() {
                    break;
                }
                offset += chunk.len() as u64;
                buf.extend_from_slice(&chunk);
            }
            Ok::<Vec<u8>, IpcError>(buf)
        }
    };

    if !is_explicit_classify_extension(&display_name) && byte_length > 0 {
        let probe = read_prefix(&cached, limits::IMAGE_HEADER_PROBE).await?;
        if is_binary_plist(&probe) {
            cached.close();
            return Err(preview_error(
                FilePreviewErrorReason::UnsupportedFormat,
                "this file format cannot be previewed",
                Some(json!({ "displayName": display_name, "byteLength": byte_length })),
            ));
        }
        if let Some((detected_kind, detected_mime)) = sniff_media_kind(&probe) {
            kind = detected_kind;
            sniffed_media_type = Some(detected_mime);
        }
    }

    match kind {
        FilePreviewKind::Video | FilePreviewKind::Audio | FilePreviewKind::Pdf => {
            let media_type = sniffed_media_type
                .or_else(|| match kind {
                    FilePreviewKind::Video => video_media_type(&display_name),
                    FilePreviewKind::Audio => audio_media_type(&display_name),
                    FilePreviewKind::Pdf => Some("application/pdf"),
                    _ => None,
                })
                .ok_or_else(|| {
                    cached.close();
                    preview_error(
                        FilePreviewErrorReason::UnsupportedFormat,
                        "this media container is not supported",
                        Some(json!({ "displayName": display_name, "byteLength": byte_length })),
                    )
                })?;
            Ok(OpenedFile {
                backing: HandleBacking::Remote { source: cached },
                display_name,
                kind,
                media_type: Some(media_type),
                byte_length,
                parent_dir: None,
                parent_identity: None,
                text: None,
                encoding: None,
                line_count: None,
                target: None,
                resolved_path_display: remote_path,
            })
        }
        FilePreviewKind::Image => {
            if byte_length > limits::IMAGE_MAX_BYTES {
                cached.close();
                return Err(too_large(
                    &display_name,
                    byte_length,
                    limits::IMAGE_MAX_BYTES,
                ));
            }
            let header = read_prefix(&cached, limits::IMAGE_HEADER_PROBE).await?;
            let signature = image_signature(&header).ok_or_else(|| {
                cached.close();
                preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this image format is not supported",
                    Some(json!({ "displayName": display_name, "byteLength": byte_length })),
                )
            })?;
            if signature.width > limits::IMAGE_MAX_AXIS as u64
                || signature.height > limits::IMAGE_MAX_AXIS as u64
            {
                cached.close();
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this image exceeds the supported per-axis pixel bound",
                    Some(json!({
                        "displayName": display_name,
                        "width": signature.width,
                        "height": signature.height,
                        "limit": limits::IMAGE_MAX_AXIS,
                    })),
                ));
            }
            let pixels = signature.width.saturating_mul(signature.height);
            if pixels > limits::IMAGE_MAX_PIXELS {
                cached.close();
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this image exceeds the supported pixel budget",
                    Some(json!({
                        "displayName": display_name,
                        "width": signature.width,
                        "height": signature.height,
                        "limit": limits::IMAGE_MAX_PIXELS,
                    })),
                ));
            }
            Ok(OpenedFile {
                backing: HandleBacking::Remote { source: cached },
                display_name,
                kind,
                media_type: Some(signature.media_type),
                byte_length,
                parent_dir: None,
                parent_identity: None,
                text: None,
                encoding: None,
                line_count: None,
                target: None,
                resolved_path_display: remote_path,
            })
        }
        FilePreviewKind::Text | FilePreviewKind::Markdown | FilePreviewKind::Html => {
            if byte_length > limits::TEXT_MAX_BYTES {
                cached.close();
                return Err(too_large(
                    &display_name,
                    byte_length,
                    limits::TEXT_MAX_BYTES,
                ));
            }
            let bytes = read_prefix(&cached, byte_length as usize).await?;
            if bytes.len() as u64 != byte_length {
                cached.close();
                return Err(preview_error(
                    FilePreviewErrorReason::FileChanged,
                    "the remote file changed while it was being opened",
                    Some(json!({ "displayName": display_name })),
                ));
            }
            if is_binary_plist(&bytes) {
                cached.close();
                return Err(preview_error(
                    FilePreviewErrorReason::UnsupportedFormat,
                    "this file format cannot be previewed",
                    Some(json!({ "displayName": display_name, "byteLength": byte_length })),
                ));
            }
            let (text, encoding) = decode_text(&bytes).ok_or_else(|| {
                cached.close();
                preview_error(
                    FilePreviewErrorReason::UnsupportedEncoding,
                    "this file is not UTF-8 or BOM-tagged UTF-16 text",
                    Some(json!({ "displayName": display_name, "byteLength": byte_length })),
                )
            })?;
            // Decoded text is sent inline; drop raw block cache bytes while keeping `inner` for `has_changed()`.
            cached.clear_cache();
            let line_count = count_lines(&text);
            if line_count > limits::MAX_RENDERED_LINES {
                cached.close();
                return Err(preview_error(
                    FilePreviewErrorReason::TooLarge,
                    "this document has too many lines to render",
                    Some(json!({
                        "displayName": display_name,
                        "lineCount": line_count,
                        "limit": limits::MAX_RENDERED_LINES,
                    })),
                ));
            }
            let target = clamp_target(&text, line, col);
            Ok(OpenedFile {
                backing: HandleBacking::Remote { source: cached },
                display_name,
                kind,
                media_type: None,
                byte_length,
                parent_dir: None,
                parent_identity: None,
                text: Some(text),
                encoding: Some(encoding),
                line_count: Some(line_count),
                target,
                resolved_path_display: remote_path,
            })
        }
    }
}

fn not_regular_file(display_name: &str) -> IpcError {
    preview_error(
        FilePreviewErrorReason::NotRegularFile,
        "only regular files can be previewed",
        Some(json!({ "displayName": display_name })),
    )
}

fn too_large(display_name: &str, byte_length: u64, limit: u64) -> IpcError {
    preview_error(
        FilePreviewErrorReason::TooLarge,
        "this file is too large to preview",
        Some(json!({
            "displayName": display_name,
            "byteLength": byte_length,
            "limit": limit,
        })),
    )
}

/// Resolves a Markdown-relative reference strictly under the document's
/// canonical directory. Absolute paths, URLs, `..` traversal and symlinks that
/// escape the boundary are all refused.
fn resolve_contained_child(boundary: &ChildBoundary, relative: &str) -> Result<PathBuf, IpcError> {
    // R5: the stored boundary path must still BE the directory object the
    // document was opened from; a rename+symlink swap moving both the stored
    // path and the candidate elsewhere is refused before canonicalization.
    if !boundary_identity_holds_after_io(boundary) {
        return Err(outside_boundary(relative));
    }
    let relative = crate::file_link::sanitize_path_token(relative)?;
    crate::file_link::reject_remote_path_spec(relative).map_err(map_session_error)?;
    if crate::file_link::is_absolute_token(relative) || relative.starts_with('~') {
        return Err(outside_boundary(relative));
    }
    let candidate = boundary.dir.join(relative);
    let canonical =
        canonical_path(&candidate).map_err(|error| match io_failure_reason(&error) {
            FilePreviewErrorReason::MissingFile => preview_error(
                FilePreviewErrorReason::MissingFile,
                "this document reference does not exist",
                Some(json!({ "displayName": relative })),
            ),
            _ => outside_boundary(relative),
        })?;
    if !canonical.starts_with(&boundary.dir) {
        return Err(outside_boundary(relative));
    }
    Ok(canonical)
}

fn outside_boundary(relative: &str) -> IpcError {
    preview_error(
        FilePreviewErrorReason::PermissionDenied,
        "this reference resolves outside the document directory",
        Some(json!({ "displayName": relative })),
    )
}

// ------------------------------------------------------------- HTTP surface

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
    headers
}

fn status_only(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

async fn serve_capability(
    State(service): State<Arc<FilePreviewService>>,
    method: Method,
    AxumPath(handle): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    // 1. exact Host authority - a forged Host never reaches a capability
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if host != Some(service.authority.as_str()) {
        return status_only(StatusCode::FORBIDDEN);
    }
    // 2. allowlisted Origin; absent Origin stays allowed for native media
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if let Some(origin) = origin {
        if !is_allowed_origin(origin) {
            return status_only(StatusCode::FORBIDDEN);
        }
    }
    // 3. unknown or revoked handle
    let record = { service.registry.lock().handles.get(&handle).cloned() };
    let Some(record) = record else {
        return status_only(StatusCode::NOT_FOUND);
    };
    if record.revoked.load(Ordering::SeqCst) {
        return status_only(StatusCode::NOT_FOUND);
    }
    // R6: every capability request refreshes the idle lease.
    record.last_access_ms.store(
        service.started_at.elapsed().as_millis() as u64,
        Ordering::Relaxed,
    );
    // 4. For local descriptors, confirm the retained inode still matches the
    // measured byte length on the blocking pool. Remote sources validate content
    // identity on each fetched block, avoiding an extra network RTT per Range GET.
    match record.backing {
        HandleBacking::Local { ref file, .. } => {
            let probe = file.try_clone();
            let current_len = match probe {
                Ok(clone) => {
                    match run_blocking(move || {
                        clone
                            .metadata()
                            .map(|metadata| metadata.len())
                            .map_err(|error| io_failure(&error, Path::new("")))
                    })
                    .await
                    {
                        Ok(len) => len,
                        _ => return status_only(StatusCode::CONFLICT),
                    }
                }
                Err(_) => return status_only(StatusCode::CONFLICT),
            };
            if current_len != record.byte_length {
                let mut response = status_only(StatusCode::CONFLICT);
                response.headers_mut().insert(
                    "x-preview-reason",
                    HeaderValue::from_static(FilePreviewErrorReason::FileChanged.as_str()),
                );
                return response;
            }
        }
        HandleBacking::Remote { ref source } => {
            if source.is_changed() {
                let mut response = status_only(StatusCode::CONFLICT);
                response.headers_mut().insert(
                    "x-preview-reason",
                    HeaderValue::from_static(FilePreviewErrorReason::FileChanged.as_str()),
                );
                return response;
            }
        }
    }
    // 5. global media concurrency gate
    let Ok(permit) = Arc::clone(&service.media_gate).try_acquire_owned() else {
        return status_only(StatusCode::TOO_MANY_REQUESTS);
    };

    let media_type = record.media_type.unwrap_or("application/octet-stream");
    let length = record.byte_length;
    // R11: HEAD never processes a Range header. RFC 9110 14.2 defines Range
    // semantics for GET; evaluating it on HEAD leaks 416s to probes.
    let range = if method == Method::HEAD {
        None
    } else {
        headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .map(|raw| parse_range_header(raw, length))
    };

    let (status, start, end) = match range {
        Some(RangeOutcome::Unsatisfiable) => {
            let mut response = status_only(StatusCode::RANGE_NOT_SATISFIABLE);
            response.headers_mut().extend(base_headers(media_type));
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{length}"))
                    .unwrap_or(HeaderValue::from_static("bytes */0")),
            );
            apply_cors(&mut response, origin);
            return response;
        }
        Some(RangeOutcome::Satisfiable { start, end }) => (StatusCode::PARTIAL_CONTENT, start, end),
        // None and Some(RangeOutcome::Ignored) both serve the whole body.
        _ => (StatusCode::OK, 0, length.saturating_sub(1)),
    };
    let body_length = if length == 0 { 0 } else { end - start + 1 };

    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response.headers_mut().extend(base_headers(media_type));
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&body_length.to_string()).unwrap_or(HeaderValue::from_static("0")),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{length}"))
                .unwrap_or(HeaderValue::from_static("bytes */0")),
        );
    }
    apply_cors(&mut response, origin);

    if method == Method::HEAD || body_length == 0 {
        return response;
    }
    match &record.backing {
        HandleBacking::Local { file, .. } => {
            let Ok(clone) = file.try_clone() else {
                return status_only(StatusCode::CONFLICT);
            };
            // R2: every chunk is a positional read, so concurrent range bodies of one
            // document never share a cursor and never wait on one another: a player
            // that stops reading cannot stall the seek that follows it.
            *response.body_mut() = Body::from_stream(chunk_stream(
                Arc::new(clone),
                start,
                body_length,
                StreamPermit::park(&record, permit),
                service.started_at,
            ));
        }
        HandleBacking::Remote { source, .. } => {
            *response.body_mut() = Body::from_stream(remote_chunk_stream(
                Arc::clone(source),
                start,
                body_length,
                StreamPermit::park(&record, permit),
                service.started_at,
            ));
        }
    }
    response
}

fn apply_cors(response: &mut Response, origin: Option<&str>) {
    if let Some(origin) = origin {
        if let Ok(value) = HeaderValue::from_str(origin) {
            // exact echo of an allowlisted origin - never `*`
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
    }
}

struct ChunkState {
    file: Arc<std::fs::File>,
    remaining: u64,
    offset: u64,
    /// Parked media permit; revoking the capability drops it even while the
    /// body is back-pressured and never polled again.
    permit: Option<StreamPermit>,
    started_at: std::time::Instant,
}

/// Reads at an absolute offset without touching the shared file cursor.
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

/// Fills up to `want` bytes from `offset`; fewer only at end of file.
fn read_chunk(file: &std::fs::File, offset: u64, want: usize) -> std::io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        match read_at(file, &mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

/// Streams the selected byte window in fixed 64 KiB chunks, never allocating the
/// whole file. Revocation is observed at every chunk boundary; the permit is
/// released before the aborted body reaches the client. Each delivered chunk
/// renews the idle lease, so one long playback request never expires mid-way.
fn chunk_stream(
    file: Arc<std::fs::File>,
    offset: u64,
    remaining: u64,
    permit: StreamPermit,
    started_at: std::time::Instant,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::unfold(
        ChunkState {
            file,
            remaining,
            offset,
            permit: Some(permit),
            started_at,
        },
        |mut state| async move {
            if state.remaining == 0 {
                return None;
            }
            let record = state
                .permit
                .as_ref()
                .map(|permit| Arc::clone(&permit.record))?;
            if record.revoked.load(Ordering::SeqCst) {
                state.permit.take();
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "preview capability revoked",
                    )),
                    state,
                ));
            }
            record.last_access_ms.store(
                state.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            let want = state.remaining.min(limits::STREAM_CHUNK_BYTES as u64) as usize;
            let file = Arc::clone(&state.file);
            let offset = state.offset;
            let read =
                ferryx_foundation::task::spawn_blocking(move || read_chunk(&file, offset, want))
                    .await
                    .unwrap_or_else(|error| Err(std::io::Error::other(error)));
            let buffer = match read {
                Ok(buffer) => buffer,
                Err(error) => {
                    state.permit.take();
                    return Some((Err(error), state));
                }
            };
            if buffer.is_empty() {
                // the retained inode shrank under us: refuse to pad the body
                state.permit.take();
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "previewed file changed on disk",
                    )),
                    state,
                ));
            }
            state.offset += buffer.len() as u64;
            state.remaining -= buffer.len() as u64;
            Some((Ok(Bytes::from(buffer)), state))
        },
    )
}

struct RemoteChunkState {
    source: Arc<CachedRemoteSource>,
    remaining: u64,
    offset: u64,
    permit: Option<StreamPermit>,
    started_at: std::time::Instant,
}

/// Streams a byte range from a remote preview source through its bounded block cache in fixed
/// 64 KiB HTTP chunks, observing revocation and renewing the idle lease at every boundary.
fn remote_chunk_stream(
    source: Arc<CachedRemoteSource>,
    offset: u64,
    remaining: u64,
    permit: StreamPermit,
    started_at: std::time::Instant,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::unfold(
        RemoteChunkState {
            source,
            remaining,
            offset,
            permit: Some(permit),
            started_at,
        },
        |mut state| async move {
            if state.remaining == 0 {
                return None;
            }
            let record = state
                .permit
                .as_ref()
                .map(|permit| Arc::clone(&permit.record))?;
            if record.revoked.load(Ordering::SeqCst) {
                state.permit.take();
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "preview capability revoked",
                    )),
                    state,
                ));
            }
            record.last_access_ms.store(
                state.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            let want = state.remaining.min(limits::STREAM_CHUNK_BYTES as u64) as usize;
            let buffer = match state.source.read_window(state.offset, want).await {
                Ok(buffer) => buffer,
                Err(RemoteReadError::Changed) => {
                    state.permit.take();
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "remote previewed file changed",
                        )),
                        state,
                    ));
                }
                Err(RemoteReadError::Io(msg)) => {
                    state.permit.take();
                    return Some((Err(std::io::Error::other(msg)), state));
                }
            };
            if buffer.is_empty() {
                state.permit.take();
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "remote previewed file ended unexpectedly",
                    )),
                    state,
                ));
            }
            state.offset += buffer.len() as u64;
            state.remaining -= buffer.len() as u64;
            Some((Ok(Bytes::from(buffer)), state))
        },
    )
}

/// Refusal reported by every preview command when the capability service did not
/// start (its loopback listener could not bind), so the app runs without previews.
pub fn preview_service_unavailable() -> IpcError {
    IpcError::new(
        IpcErrorCode::Unsupported,
        "File previews are unavailable because the preview service could not start. Restart Ferryx to try again.",
    )
    .with_details(json!({ "reason": "previewServiceUnavailable" }))
}

/// The managed preview service, or [`preview_service_unavailable`] when it is absent.
pub fn require_preview_service<T>(service: Option<T>) -> Result<T, IpcError> {
    service.ok_or_else(preview_service_unavailable)
}

/// Pure helper evaluating whether file metadata on disk has changed since open.
pub fn file_changed_since(path: &Path, byte_length: u64, modified: Option<SystemTime>) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return true;
    };
    if metadata.len() != byte_length {
        return true;
    }
    if metadata.modified().ok() != modified {
        return true;
    }
    false
}

#[cfg(test)]
#[path = "file_preview_tests.rs"]
mod file_preview_tests;
