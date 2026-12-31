//! Read-only, jailed worktree file read for paired phone and web devices
//! (`POST /api/v1/workspace/worktree-file-read`).
//!
//! The machine-scoped `/api/v1/workspace/file-read` serves any host path to a machine peer.
//! This route admits every live paired device instead, View or Control, mirror or machine
//! scope, so it is narrower in everything else: the file must canonically resolve inside one
//! session's or managed worktree's root (symlinks and `..` cannot leave it), it must be a
//! regular text file within the desktop preview's text bounds, and the answer carries only the
//! root-relative path, never a host path. Nothing here writes or lists.
use super::server::{machine_error, Refusal};
use crate::paired_host::file_read::content_version;
use axum::http::StatusCode;
use base64::Engine as _;
use ferryx_foundation::file_preview_text::{count_lines, decode_text, limits};
use ferryx_foundation::preview_assets::{resolve_asset_chain, AssetError};
pub use ferryx_foundation::sensitive_path::is_sensitive_path;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

pub const WORKTREE_FILE_READ_V2_CAPABILITY: &str = "worktreeFileReadV2";
pub const MAX_BINARY_CHUNK_BYTES: u64 = 512 * 1024;
/// Audio, video and PDF share the desktop's ceiling for a file fetched from another machine.
pub const MEDIA_MAX_BYTES: u64 = ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES as u64;

const MAX_PATH_CHARS: usize = 4096;
const MAX_SYMLINK_HOPS: usize = 40;

/// `POST /api/v1/workspace/worktree-file-read` body: exactly one of `sessionId` and
/// `worktreeId` names the root; `path` is relative to it, or absolute inside it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeFileReadRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    /// `<workspaceId>/<slug>`, the address the remote git write routes use for a managed
    /// worktree.
    #[serde(default)]
    pub worktree_id: Option<String>,
    pub path: String,
    /// 1-based line the viewer jumps to; answered clamped to the document.
    #[serde(default)]
    pub line: Option<u32>,
    /// When true (v2 capability), binary previews (image/audio/video/pdf) are returned with
    /// mediaType, size, and bounded chunk data instead of refusing with `FILE_BINARY`.
    #[serde(default)]
    pub include_binary: bool,
    /// Byte offset for bounded binary range/chunk reads.
    #[serde(default)]
    pub offset: Option<u64>,
    /// Maximum bytes to read for a binary chunk (clamped to `MAX_BINARY_CHUNK_BYTES`).
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// The `version` the first chunk answered. Required past offset 0; a file that no longer
    /// matches it is refused with `FILE_CHANGED`.
    #[serde(default)]
    pub version: Option<String>,
    /// Which agent's transcript reader checks that a path outside the worktree was shown in
    /// this session. It selects a reader only; the evidence is always read from this host.
    #[serde(default)]
    pub registry_id: Option<String>,
    /// Reads an asset of the document at `path` instead of the document: each entry is a
    /// reference, as written, in the file before it (`style.css`, then its `bg.png`). The server
    /// parses those files itself.
    #[serde(default)]
    pub asset_refs: Vec<String>,
}

/// How one admitted file is read.
#[derive(Debug, Default, Clone)]
pub struct ReadOptions {
    pub line: Option<u32>,
    pub include_binary: bool,
    pub offset: Option<u64>,
    pub max_bytes: Option<u64>,
    pub version: Option<String>,
    /// Set for a verified document asset, which is served in chunks under this type.
    pub asset_type: Option<&'static str>,
}

/// The root a request reads under.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadRoot {
    Session(String),
    Worktree { workspace_id: String, slug: String },
}

impl WorktreeFileReadRequest {
    pub fn options(&self) -> ReadOptions {
        ReadOptions {
            line: self.line,
            include_binary: self.include_binary,
            offset: self.offset,
            max_bytes: self.max_bytes,
            version: self.version.clone(),
            asset_type: None,
        }
    }

    pub fn root(&self) -> Result<ReadRoot, WorktreeFileReadError> {
        fn present(value: &Option<String>) -> Option<&str> {
            value.as_deref().filter(|v| !v.is_empty())
        }
        match (present(&self.session_id), present(&self.worktree_id)) {
            (Some(session), None) => Ok(ReadRoot::Session(session.to_string())),
            (None, Some(worktree)) => match worktree.split_once('/') {
                Some((workspace_id, slug)) if !workspace_id.is_empty() && !slug.is_empty() => {
                    Ok(ReadRoot::Worktree {
                        workspace_id: workspace_id.to_string(),
                        slug: slug.to_string(),
                    })
                }
                _ => Err(WorktreeFileReadError::InvalidRequest),
            },
            _ => Err(WorktreeFileReadError::InvalidRequest),
        }
    }
}

/// The served file. `truncated` is always false: content past the bounds is refused with
/// `FILE_TOO_LARGE`, never cut.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeFileRead {
    /// Root-relative, `/`-separated.
    pub rel_path: String,
    pub text: String,
    /// Fence language for the viewer's highlighter: the lower-cased extension, `dockerfile` for
    /// a `Dockerfile`, or `None`.
    pub language: Option<String>,
    pub truncated: bool,
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eof: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Content stamp of a binary file; every chunk of one download carries the same value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Typed refusal; `code()` is the machine error code put on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeFileReadError {
    InvalidRequest,
    /// Lexically or canonically outside the root, including a symlink that leaves it.
    OutsideWorktree,
    /// Outside the worktree and not established as shown in the session's chat or terminal output.
    NotShownInSession,
    /// Nothing readable as a file at the path: missing, a directory or another non-regular file.
    NotFound,
    Binary,
    TooLarge,
    /// The file no longer matches the version the download started with.
    Changed,
    /// Not referenced by the document, outside its tree, a cycle, or not an asset type.
    AssetRefused,
    /// The session or worktree lives on an SSH remote or another paired host.
    UnsupportedRemote,
    SessionNotFound,
    WorktreeNotFound,
    Denied,
    Unavailable,
}

impl WorktreeFileReadError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::OutsideWorktree => "FILE_OUTSIDE_WORKTREE",
            Self::NotShownInSession => "FILE_NOT_SHOWN_IN_SESSION",
            Self::NotFound => "FILE_NOT_FOUND",
            Self::Binary => "FILE_BINARY",
            Self::TooLarge => "FILE_TOO_LARGE",
            Self::Changed => "FILE_CHANGED",
            Self::AssetRefused => "FILE_ASSET_REFUSED",
            Self::UnsupportedRemote => "UNSUPPORTED_REMOTE_FILE",
            Self::SessionNotFound => "SESSION_NOT_FOUND",
            Self::WorktreeNotFound => "WORKTREE_NOT_FOUND",
            Self::Denied => "PERMISSION_DENIED",
            Self::Unavailable => "MACHINE_SERVICE_UNAVAILABLE",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest | Self::UnsupportedRemote => StatusCode::BAD_REQUEST,
            Self::OutsideWorktree | Self::NotShownInSession | Self::AssetRefused | Self::Denied => {
                StatusCode::FORBIDDEN
            }
            Self::NotFound | Self::SessionNotFound | Self::WorktreeNotFound => {
                StatusCode::NOT_FOUND
            }
            Self::Binary => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Changed => StatusCode::CONFLICT,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl From<AssetError> for WorktreeFileReadError {
    fn from(error: AssetError) -> Self {
        match error {
            AssetError::Unreferenced
            | AssetError::Outside
            | AssetError::Type
            | AssetError::Cycle => Self::AssetRefused,
            AssetError::Sensitive => Self::Denied,
            AssetError::Missing => Self::NotFound,
            AssetError::TooLarge => Self::TooLarge,
        }
    }
}

impl From<WorktreeFileReadError> for Refusal {
    fn from(error: WorktreeFileReadError) -> Self {
        machine_error(error.status(), error.code()).into()
    }
}

fn io_error(error: std::io::Error) -> WorktreeFileReadError {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            WorktreeFileReadError::NotFound
        }
        std::io::ErrorKind::PermissionDenied => WorktreeFileReadError::Denied,
        _ => WorktreeFileReadError::Unavailable,
    }
}

/// Removes `.` and resolves `..` without touching the filesystem; `..` never climbs past the
/// filesystem root.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn language_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if lower == "dockerfile" || lower.starts_with("dockerfile.") {
        return Some("dockerfile".into());
    }
    if matches!(
        lower.as_str(),
        ".bashrc" | ".bash_profile" | ".zshrc" | ".zprofile" | ".profile"
    ) {
        return Some("bash".into());
    }
    if matches!(lower.as_str(), "makefile" | "gnumakefile") {
        return Some("makefile".into());
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

/// Opens without following a final symlink, and without blocking on a FIFO swapped in after
/// the checks; the descriptor is re-checked as a regular file by the caller.
fn open_read_only(path: &Path) -> Result<std::fs::File, WorktreeFileReadError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, so the fstat below refuses it.
        options.custom_flags(0x0020_0000);
    }
    options.open(path).map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return WorktreeFileReadError::OutsideWorktree;
        }
        io_error(error)
    })
}

/// The path the kernel reports for an open descriptor, or `None` where it cannot say. A parent
/// directory swapped for a symlink between the canonical check and `open()` shows up here as a
/// path outside the root, because only the final component is opened with `O_NOFOLLOW`.
#[cfg(target_os = "macos")]
pub fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::unix::{ffi::OsStrExt, io::AsRawFd};
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL-terminated, into `buffer`.
    let written = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) };
    if written == -1 {
        return None;
    }
    let length = buffer.iter().position(|byte| *byte == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        &buffer[..length],
    )))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::unix::io::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

#[cfg(windows)]
pub fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buffer = vec![0u16; 1024];
    loop {
        // SAFETY: the handle is open for the call, and `buffer` holds `buffer.len()` units.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as _,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        match written {
            0 => return None,
            n if n < buffer.len() => {
                let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n]));
                return Some(without_verbatim_prefix(&path));
            }
            needed => buffer.resize(needed + 1, 0),
        }
    }
}

/// No descriptor-to-path query is wired for this target, so containment cannot be proven and
/// the read is refused rather than trusted.
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub fn opened_path(_file: &std::fs::File) -> Option<PathBuf> {
    None
}

/// `\\?\C:\x` -> `C:\x` and `\\?\UNC\host\share` -> `\\host\share`, so a final path and a
/// canonicalized root compare component by component whichever spelling each one uses, and
/// Windows `Path::components()` still splits `/` and `..` instead of treating them literally
/// under a verbatim prefix. Strips repeated `\\?\` prefixes iteratively and never slices inside
/// a multi-byte UTF-8 character.
#[cfg(any(windows, test, feature = "test-support"))]
pub fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let owned = path.to_string_lossy();
    let mut s = owned.as_ref();
    while let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
        {
            let tail = &rest[4..];
            // Only rewrite a real UNC `host\share`; never synthesize a verbatim (`\\?\`),
            // device (`\\.\`), or empty (`\\`) prefix out of `\\?\UNC\?...` / `\\?\UNC\....`.
            if !tail.is_empty() && !matches!(tail.as_bytes()[0], b'?' | b'.' | b'\\' | b'/') {
                return PathBuf::from(format!(r"\\{tail}"));
            }
            break;
        }
        // Only strip `\\?\` when followed by an explicit drive root (`C:\` / `C:/`) or another
        // nested `\\?\`. Never strip `\\?\Volume{...}\...`, `\\?\GLOBALROOT\...`, or
        // `\\?\relative` into a relative path.
        let is_drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        if is_drive || rest.starts_with(r"\\?\") {
            s = rest;
        } else {
            break;
        }
    }
    if s.len() != owned.len() {
        PathBuf::from(s)
    } else {
        path.to_path_buf()
    }
}

#[cfg(any(windows, test, feature = "test-support"))]
#[derive(Debug, PartialEq, Eq)]
enum WindowsRootPrefix {
    Drive(u8),
    Unc(String, String),
}

#[cfg(any(windows, test, feature = "test-support"))]
fn split_windows_absolute(raw: &str) -> Option<(WindowsRootPrefix, String, Vec<&str>)> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        let drive = bytes[0].to_ascii_uppercase();
        let prefix_str = format!("{}:\\", drive as char);
        let segs = raw[3..]
            .split(['\\', '/'])
            .filter(|seg| !seg.is_empty())
            .collect();
        return Some((WindowsRootPrefix::Drive(drive), prefix_str, segs));
    }
    if let Some(rest) = raw.strip_prefix(r"\\").or_else(|| raw.strip_prefix("//")) {
        // Never treat device (`\\.\`) or verbatim (`\\?\`) namespaces as UNC shares.
        if rest.is_empty() || matches!(rest.as_bytes()[0], b'?' | b'.' | b'\\' | b'/') {
            return None;
        }
        let mut parts = rest.split(['\\', '/']).filter(|seg| !seg.is_empty());
        let host = parts.next()?;
        let share = parts.next()?;
        let prefix_str = format!(r"\\{host}\{share}\");
        let segs = parts.collect();
        return Some((
            WindowsRootPrefix::Unc(host.to_ascii_lowercase(), share.to_ascii_lowercase()),
            prefix_str,
            segs,
        ));
    }
    None
}

/// Returns the single candidate ancestor at the exact component depth of `comparable_root` when
/// `candidate` shares its Windows drive or UNC `(host, share)` prefix. Never probes mismatched
/// drives, UNC shares, Win32 device paths, root-relative paths, or any path deeper than the root.
#[cfg(any(windows, test, feature = "test-support"))]
pub fn windows_short_root_candidate(candidate: &Path, comparable_root: &Path) -> Option<PathBuf> {
    let cand_str = candidate.to_str()?;
    let root_str = comparable_root.to_str()?;
    let (cand_prefix, prefix_str, cand_segs) = split_windows_absolute(cand_str)?;
    let (root_prefix, _, root_segs) = split_windows_absolute(root_str)?;
    if cand_prefix != root_prefix || cand_segs.len() < root_segs.len() {
        return None;
    }
    let mut out = prefix_str;
    for (idx, seg) in cand_segs.iter().take(root_segs.len()).enumerate() {
        if idx > 0 {
            out.push('\\');
        }
        out.push_str(seg);
    }
    Some(PathBuf::from(out))
}

#[cfg(windows)]
fn comparable(path: &Path) -> PathBuf {
    without_verbatim_prefix(path)
}

#[cfg(not(windows))]
fn comparable(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Component-wise containment check, stripping Windows verbatim prefixes and comparing
/// components case-insensitively on Windows while keeping exact component equality on Unix.
pub fn path_starts_with(path: &Path, base: &Path) -> bool {
    #[cfg(windows)]
    {
        let path = comparable(path);
        let base = comparable(base);
        let mut path_components = path.components();
        for base_component in base.components() {
            let Some(path_component) = path_components.next() else {
                return false;
            };
            if !path_component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&base_component.as_os_str().to_string_lossy())
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        path.starts_with(base)
    }
}

/// Whether `input` is a pure relative path (no root dir or Windows drive/UNC prefix) that may
/// legitimately be anchored at a session's live working directory inside the worktree root.
pub fn is_pure_relative(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let path = comparable(Path::new(input));
    !path
        .components()
        .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
}

/// Root-relative `/`-separated path for a canonical file already proven inside `canonical_root`.
fn relative_slash_path(canonical: &Path, canonical_root: &Path) -> Option<String> {
    if !path_starts_with(canonical, canonical_root) {
        return None;
    }
    let canonical = comparable(canonical);
    let canonical_root = comparable(canonical_root);
    let root_len = canonical_root.components().count();
    Some(
        canonical
            .components()
            .skip(root_len)
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// The post-open half of the jail: the descriptor actually opened must sit under the canonical
/// root. An unknown path is refused.
pub fn ensure_opened_inside(
    opened: Option<&Path>,
    canonical_root: &Path,
) -> Result<(), WorktreeFileReadError> {
    match opened {
        Some(opened) if path_starts_with(opened, canonical_root) => Ok(()),
        _ => Err(WorktreeFileReadError::OutsideWorktree),
    }
}

pub(crate) fn paths_equal(a: &Path, b: &Path) -> bool {
    path_starts_with(a, b) && path_starts_with(b, a)
}

fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

enum ResolveStep {
    Parent,
    Normal(std::ffi::OsString),
}

/// Resolves `candidate` under `matched_root` step by step using bounded-hop symlink expansion
/// (`VecDeque`), without ever following a symlink or reparse point outside `canonical_root`.
/// This eliminates existence and permission oracles for external paths across single-hop,
/// multi-hop, dangling, and `<symlink>/..` chains.
fn resolve_inside_root(
    candidate: &Path,
    matched_root: &Path,
    canonical_root: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, WorktreeFileReadError> {
    let candidate = comparable(candidate);
    let matched_root = comparable(matched_root);
    let root_len = matched_root.components().count();
    let mut pending: VecDeque<ResolveStep> = VecDeque::new();
    for component in candidate.components().skip(root_len) {
        let Component::Normal(segment) = component else {
            return Err(WorktreeFileReadError::OutsideWorktree);
        };
        pending.push_back(ResolveStep::Normal(segment.to_os_string()));
    }

    let mut rel_segments: Vec<std::ffi::OsString> = Vec::new();
    let mut hops = 0usize;

    while let Some(step) = pending.pop_front() {
        let segment = match step {
            ResolveStep::Parent => {
                if rel_segments.pop().is_none() {
                    return Err(WorktreeFileReadError::OutsideWorktree);
                }
                continue;
            }
            ResolveStep::Normal(seg) => seg,
        };
        let mut next = canonical_root.to_path_buf();
        for part in &rel_segments {
            next.push(part);
        }
        next.push(&segment);
        let meta = std::fs::symlink_metadata(&next).map_err(io_error)?;
        if is_link_or_reparse(&meta) {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return Err(WorktreeFileReadError::OutsideWorktree);
            }
            match std::fs::read_link(&next) {
                Ok(raw_target) => {
                    let target = comparable(&raw_target);
                    let mut prepend = Vec::new();
                    if target.is_absolute() {
                        let Some(target_root) = allowed_roots
                            .iter()
                            .find(|allowed| path_starts_with(&target, allowed))
                        else {
                            return Err(WorktreeFileReadError::OutsideWorktree);
                        };
                        let target_root = comparable(target_root);
                        let target_root_len = target_root.components().count();
                        rel_segments.clear();
                        for comp in target.components().skip(target_root_len) {
                            match comp {
                                Component::CurDir => {}
                                Component::ParentDir => prepend.push(ResolveStep::Parent),
                                Component::Normal(seg) => {
                                    prepend.push(ResolveStep::Normal(seg.to_os_string()))
                                }
                                _ => return Err(WorktreeFileReadError::OutsideWorktree),
                            }
                        }
                    } else {
                        for comp in target.components() {
                            match comp {
                                Component::CurDir => {}
                                Component::ParentDir => prepend.push(ResolveStep::Parent),
                                Component::Normal(seg) => {
                                    prepend.push(ResolveStep::Normal(seg.to_os_string()))
                                }
                                // A relative target carrying a root dir or Windows drive prefix
                                // (e.g. `\foo` or `C:foo`) cannot stay inside the jail.
                                _ => return Err(WorktreeFileReadError::OutsideWorktree),
                            }
                        }
                    }
                    for item in prepend.into_iter().rev() {
                        pending.push_front(item);
                    }
                }
                Err(_) => {
                    // On Windows, non-symlink cloud reparse points (e.g. OneDrive placeholders)
                    // fail `read_link`; allow them only if they are not symlinks and resolve
                    // canonically inside `canonical_root`. Otherwise fail closed.
                    if meta.file_type().is_symlink() {
                        return Err(WorktreeFileReadError::OutsideWorktree);
                    }
                    let resolved = std::fs::canonicalize(next)
                        .map_err(|_| WorktreeFileReadError::OutsideWorktree)?;
                    if !path_starts_with(&resolved, canonical_root) {
                        return Err(WorktreeFileReadError::OutsideWorktree);
                    }
                    let resolved_cmp = comparable(&resolved);
                    let canon_cmp = comparable(canonical_root);
                    let base_len = canon_cmp.components().count();
                    rel_segments.clear();
                    for comp in resolved_cmp.components().skip(base_len) {
                        let Component::Normal(seg) = comp else {
                            return Err(WorktreeFileReadError::OutsideWorktree);
                        };
                        rel_segments.push(seg.to_os_string());
                    }
                }
            }
        } else {
            rel_segments.push(segment);
        }
    }

    let mut final_path = canonical_root.to_path_buf();
    for part in &rel_segments {
        final_path.push(part);
    }
    let canonical = std::fs::canonicalize(final_path).map_err(io_error)?;
    if !path_starts_with(&canonical, canonical_root) {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    Ok(canonical)
}

/// Known uncanonicalized spellings of `canonical_root` that may appear in absolute paths printed
/// by a shell or agent (e.g. a symlinked workspace root or macOS `/var` / `/tmp` -> `/private/*`).
/// Every alias must be absolute and its lexically normalized spelling must itself canonicalize to
/// `canonical_root` before admission.
fn verified_root_aliases(
    root: &Path,
    canonical_root: &Path,
    extra_aliases: &[PathBuf],
) -> Vec<PathBuf> {
    let mut allowed = vec![lexical(&comparable(canonical_root))];
    let mut maybe_add = |candidate: &Path| {
        let lex = lexical(&comparable(candidate));
        if !lex.is_absolute() || allowed.iter().any(|existing| paths_equal(existing, &lex)) {
            return;
        }
        if std::fs::canonicalize(&lex)
            .ok()
            .is_some_and(|resolved| paths_equal(&resolved, canonical_root))
        {
            allowed.push(lex);
        }
    };
    maybe_add(root);
    for alias in extra_aliases {
        maybe_add(alias);
    }
    #[cfg(target_os = "macos")]
    {
        for (private_prefix, public_prefix) in [
            ("/private/var", "/var"),
            ("/private/tmp", "/tmp"),
            ("/private/etc", "/etc"),
        ] {
            if let Ok(rest) = canonical_root.strip_prefix(private_prefix) {
                let public = Path::new(public_prefix).join(rest);
                maybe_add(&public);
            }
        }
    }
    allowed
}

/// Reads `input` under `root`. Blocking: call only on a blocking worker.
pub fn read_in_root(
    root: &Path,
    input: &str,
    line: Option<u32>,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    read_in_root_with_options(root, &[], None, input, line)
}

/// Reads `input` under `root`, accepting verified uncanonicalized `root_aliases` for absolute
/// inputs and an optional `relative_base` (must itself canonicalize inside `root`) for relative
/// inputs such as a shell's live working directory. The returned `rel_path` and jail are always
/// anchored at `root`. Blocking: call only on a blocking worker.
pub fn read_in_root_with_options(
    root: &Path,
    root_aliases: &[PathBuf],
    relative_base: Option<&Path>,
    input: &str,
    line: Option<u32>,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    let options = ReadOptions {
        line,
        ..ReadOptions::default()
    };
    read_in_root_ranged(root, root_aliases, relative_base, input, &options)
}

/// Opens `input` inside `root` without reading its contents, returning the verified descriptor,
/// canonical path, and root-relative path. Shared by both text/chunk reads and HTTP Range streams.
pub(crate) fn open_in_root_file(
    root: &Path,
    root_aliases: &[PathBuf],
    relative_base: Option<&Path>,
    input: &str,
) -> Result<(std::fs::File, PathBuf, String), WorktreeFileReadError> {
    if input.is_empty() || input.len() > MAX_PATH_CHARS || input.chars().any(char::is_control) {
        return Err(WorktreeFileReadError::InvalidRequest);
    }
    let canonical_root =
        std::fs::canonicalize(root).map_err(|_| WorktreeFileReadError::WorktreeNotFound)?;
    let allowed_roots = verified_root_aliases(root, &canonical_root, root_aliases);
    let requested = comparable(Path::new(input));
    let candidate = if requested.is_absolute() {
        lexical(&requested)
    } else {
        let anchor = match relative_base {
            Some(base) => {
                let canonical_base =
                    std::fs::canonicalize(base).map_err(|_| WorktreeFileReadError::NotFound)?;
                if !path_starts_with(&canonical_base, &canonical_root) {
                    return Err(WorktreeFileReadError::OutsideWorktree);
                }
                lexical(&comparable(&canonical_base))
            }
            None => lexical(&comparable(&canonical_root)),
        };
        lexical(&anchor.join(&requested))
    };
    let matched_root: PathBuf = match allowed_roots
        .iter()
        .find(|allowed| path_starts_with(&candidate, allowed))
    {
        Some(allowed) => allowed.clone(),
        None => {
            #[cfg(windows)]
            {
                let comparable_root = comparable(&canonical_root);
                let short_root = if requested.is_absolute() {
                    windows_short_root_candidate(&candidate, &comparable_root).filter(|ancestor| {
                        std::fs::canonicalize(ancestor)
                            .ok()
                            .is_some_and(|resolved| paths_equal(&resolved, &canonical_root))
                    })
                } else {
                    None
                };
                match short_root {
                    Some(root_alias) => root_alias,
                    None => return Err(WorktreeFileReadError::OutsideWorktree),
                }
            }
            #[cfg(not(windows))]
            return Err(WorktreeFileReadError::OutsideWorktree);
        }
    };
    let canonical =
        resolve_inside_root(&candidate, &matched_root, &canonical_root, &allowed_roots)?;
    if !std::fs::symlink_metadata(&canonical)
        .map_err(io_error)?
        .is_file()
    {
        return Err(WorktreeFileReadError::NotFound);
    }
    let file = open_read_only(&canonical)?;
    ensure_opened_inside(opened_path(&file).as_deref(), &canonical_root)?;
    let rel_path = relative_slash_path(&canonical, &canonical_root)
        .ok_or(WorktreeFileReadError::OutsideWorktree)?;
    Ok((file, canonical, rel_path))
}

/// [`read_in_root_with_options`] that can also answer one bounded chunk of a binary preview.
pub fn read_in_root_ranged(
    root: &Path,
    root_aliases: &[PathBuf],
    relative_base: Option<&Path>,
    input: &str,
    options: &ReadOptions,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    let (file, canonical, rel_path) = open_in_root_file(root, root_aliases, relative_base, input)?;
    read_file_with_options(file, &canonical, rel_path, options)
}

pub fn detect_binary_kind_and_mime(path: &Path) -> Option<(&'static str, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image", "image/png")),
        "jpg" | "jpeg" => Some(("image", "image/jpeg")),
        "gif" => Some(("image", "image/gif")),
        "webp" => Some(("image", "image/webp")),
        "bmp" => Some(("image", "image/bmp")),
        "ico" => Some(("image", "image/x-icon")),
        "svg" => Some(("image", "image/svg+xml")),
        "mp3" => Some(("audio", "audio/mpeg")),
        "wav" => Some(("audio", "audio/wav")),
        "ogg" | "oga" => Some(("audio", "audio/ogg")),
        "m4a" => Some(("audio", "audio/mp4")),
        "aac" => Some(("audio", "audio/aac")),
        "flac" => Some(("audio", "audio/flac")),
        "opus" => Some(("audio", "audio/opus")),
        "mp4" | "m4v" => Some(("video", "video/mp4")),
        "mov" => Some(("video", "video/quicktime")),
        "webm" => Some(("video", "video/webm")),
        "ogv" => Some(("video", "video/ogg")),
        "pdf" => Some(("pdf", "application/pdf")),
        _ => None,
    }
}

fn read_file_with_options(
    mut file: std::fs::File,
    canonical: &Path,
    rel_path: String,
    options: &ReadOptions,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    let line = options.line;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    let total_size = metadata.len();
    if options.include_binary {
        let detected = match options.asset_type {
            Some(mime) if mime.starts_with("image/") => Some(("image", mime)),
            Some(mime) => Some(("asset", mime)),
            None => detect_binary_kind_and_mime(canonical),
        };
        if let Some((kind, mime)) = detected {
            let start = options.offset.unwrap_or(0);
            let version = content_version(&metadata);
            match options.version.as_deref() {
                Some(expected) if expected != version => {
                    return Err(WorktreeFileReadError::Changed)
                }
                None if start > 0 => return Err(WorktreeFileReadError::InvalidRequest),
                _ => {}
            }
            let ceiling = if kind == "image" {
                limits::IMAGE_MAX_BYTES
            } else {
                MEDIA_MAX_BYTES
            };
            if total_size > ceiling {
                return Err(WorktreeFileReadError::TooLarge);
            }
            if start > total_size {
                return Err(WorktreeFileReadError::InvalidRequest);
            }
            let chunk_limit = options
                .max_bytes
                .unwrap_or(MAX_BINARY_CHUNK_BYTES)
                .clamp(1, MAX_BINARY_CHUNK_BYTES);
            file.seek(SeekFrom::Start(start)).map_err(io_error)?;
            let mut buf = Vec::with_capacity(chunk_limit.min(total_size - start) as usize);
            (&mut file)
                .take(chunk_limit)
                .read_to_end(&mut buf)
                .map_err(io_error)?;
            // A write that lands while the chunk is read must not be served under the old stamp.
            if content_version(&file.metadata().map_err(io_error)?) != version {
                return Err(WorktreeFileReadError::Changed);
            }
            let bytes_read = buf.len() as u64;
            let eof = start.saturating_add(bytes_read) >= total_size;
            return Ok(WorktreeFileRead {
                rel_path,
                text: String::new(),
                language: None,
                truncated: false,
                line: None,
                kind: Some(kind.to_string()),
                media_type: Some(mime.to_string()),
                size: Some(total_size),
                offset: Some(start),
                bytes_read: Some(bytes_read),
                eof: Some(eof),
                data_base64: Some(base64::engine::general_purpose::STANDARD.encode(&buf)),
                version: Some(version),
            });
        }
    }
    if total_size > limits::TEXT_MAX_BYTES {
        return Err(WorktreeFileReadError::TooLarge);
    }
    // Capped at the ceiling plus one byte, so a file that grows after the stat cannot drive an
    // unbounded allocation; the surplus byte proves overflow.
    let mut bytes = Vec::with_capacity(total_size as usize);
    file.take(limits::TEXT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > limits::TEXT_MAX_BYTES {
        return Err(WorktreeFileReadError::TooLarge);
    }
    let (text, _) = decode_text(&bytes).ok_or(WorktreeFileReadError::Binary)?;
    let lines = count_lines(&text);
    if lines > limits::MAX_RENDERED_LINES {
        return Err(WorktreeFileReadError::TooLarge);
    }
    Ok(WorktreeFileRead {
        language: language_of(canonical),
        rel_path,
        text,
        truncated: false,
        line: if lines == 0 {
            None
        } else {
            line.map(|line| line.clamp(1, lines as u32))
        },
        kind: None,
        media_type: None,
        size: None,
        offset: None,
        bytes_read: None,
        eof: None,
        data_base64: None,
        version: None,
    })
}

/// Opens a shown file outside any worktree without reading its contents.
pub(crate) fn open_outside_worktree_shown_file(
    path: &Path,
) -> Result<(std::fs::File, PathBuf, String), WorktreeFileReadError> {
    let candidate = lexical(path);
    let text = candidate
        .to_str()
        .ok_or(WorktreeFileReadError::InvalidRequest)?;
    if !candidate.is_absolute()
        || text.chars().count() > MAX_PATH_CHARS
        || text.chars().any(char::is_control)
    {
        return Err(WorktreeFileReadError::InvalidRequest);
    }
    if is_sensitive_path(&candidate) {
        return Err(WorktreeFileReadError::Denied);
    }
    let meta = std::fs::symlink_metadata(&candidate).map_err(io_error)?;
    if meta.file_type().is_symlink() {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    if !meta.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    let canonical = std::fs::canonicalize(&candidate).map_err(io_error)?;
    if is_sensitive_path(&comparable(&canonical)) {
        return Err(WorktreeFileReadError::Denied);
    }
    let file = open_read_only(&canonical)?;
    let opened = opened_path(&file).ok_or(WorktreeFileReadError::OutsideWorktree)?;
    if !paths_equal(&comparable(&opened), &comparable(&canonical)) {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    let rel_path = comparable(&canonical).to_string_lossy().replace('\\', "/");
    Ok((file, canonical, rel_path))
}

/// Opens `path`, an absolute host path outside every worktree, for a Control device after the
/// server verified that the session showed it. A final symlink is refused, a symlinked parent is
/// resolved and the sensitive-path rule applies to where it leads, and the descriptor actually
/// opened must be that resolved file. Blocking: call only on a blocking worker.
pub fn read_outside_worktree_shown(
    path: &Path,
    options: &ReadOptions,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    let (file, canonical, rel_path) = open_outside_worktree_shown_file(path)?;
    read_file_with_options(file, &canonical, rel_path, options)
}

/// Reads the asset `chain` names from an already authorized `document`. A document inside
/// `root` keeps the worktree rule; one outside it keeps its own tree and the sensitive-path
/// rule. Blocking: call only on a blocking worker.
pub fn read_document_asset(
    root: Option<&Path>,
    document: &WorktreeFileRead,
    chain: &[String],
    options: &ReadOptions,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    let served = Path::new(&document.rel_path);
    // An in-root read answers a root-relative path, an outside read an absolute one.
    let (path, root) = match root {
        Some(root) if served.is_relative() => {
            let root = std::fs::canonicalize(root).map_err(io_error)?;
            (root.join(served), Some(root))
        }
        _ => (served.to_path_buf(), None),
    };
    let tree = match &root {
        Some(root) => root.as_path(),
        None => path.parent().ok_or(WorktreeFileReadError::AssetRefused)?,
    };
    let asset = resolve_asset_chain(&path, tree, root.is_none(), chain)?;
    let options = ReadOptions {
        include_binary: true,
        asset_type: Some(asset.media_type),
        line: None,
        ..options.clone()
    };
    match &root {
        Some(root) => {
            let asset = asset.path.to_str().ok_or(WorktreeFileReadError::NotFound)?;
            read_in_root_ranged(root, &[], None, asset, &options)
        }
        None => read_outside_worktree_shown(&asset.path, &options),
    }
}
