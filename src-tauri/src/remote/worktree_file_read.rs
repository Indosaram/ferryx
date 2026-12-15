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
use crate::ipc::file_preview_text::{count_lines, decode_text, limits};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_PATH_CHARS: usize = 4096;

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
}

/// The root a request reads under.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadRoot {
    Session(String),
    Worktree { workspace_id: String, slug: String },
}

impl WorktreeFileReadRequest {
    pub fn root(&self) -> Result<ReadRoot, WorktreeFileReadError> {
        fn present(value: &Option<String>) -> Option<&str> {
            value.as_deref().filter(|v| !v.is_empty())
        }
        match (present(&self.session_id), present(&self.worktree_id)) {
            (Some(session), None) => Ok(ReadRoot::Session(session.to_string())),
            (None, Some(worktree)) => match worktree.rsplit_once('/') {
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
}

/// Typed refusal; `code()` is the machine error code put on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeFileReadError {
    InvalidRequest,
    /// Lexically or canonically outside the root, including a symlink that leaves it.
    OutsideWorktree,
    /// Nothing readable as a file at the path: missing, a directory or another non-regular file.
    NotFound,
    Binary,
    TooLarge,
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
            Self::NotFound => "FILE_NOT_FOUND",
            Self::Binary => "FILE_BINARY",
            Self::TooLarge => "FILE_TOO_LARGE",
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
            Self::OutsideWorktree | Self::Denied => StatusCode::FORBIDDEN,
            Self::NotFound | Self::SessionNotFound | Self::WorktreeNotFound => {
                StatusCode::NOT_FOUND
            }
            Self::Binary => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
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
        std::io::ErrorKind::NotFound => WorktreeFileReadError::NotFound,
        std::io::ErrorKind::PermissionDenied => WorktreeFileReadError::Denied,
        _ => WorktreeFileReadError::Unavailable,
    }
}

/// Removes `.` and resolves `..` without touching the filesystem; `..` never climbs past the
/// filesystem root.
fn lexical(path: &Path) -> PathBuf {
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
    if name.eq_ignore_ascii_case("dockerfile") {
        return Some("dockerfile".into());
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

/// Reads `input` under `root`. Blocking: call only on a blocking worker.
pub fn read_in_root(
    root: &Path,
    input: &str,
    line: Option<u32>,
) -> Result<WorktreeFileRead, WorktreeFileReadError> {
    if input.is_empty() || input.len() > MAX_PATH_CHARS || input.chars().any(char::is_control) {
        return Err(WorktreeFileReadError::InvalidRequest);
    }
    let canonical_root =
        std::fs::canonicalize(root).map_err(|_| WorktreeFileReadError::WorktreeNotFound)?;
    let lexical_root = lexical(root);
    let requested = Path::new(input);
    let candidate = lexical(&if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        lexical_root.join(requested)
    });
    // Refused before any filesystem access, so a path outside the root learns nothing about
    // what exists there. An absolute path may spell the root either way (e.g. macOS `/var`
    // and `/private/var`).
    if !(candidate.starts_with(&lexical_root) || candidate.starts_with(&canonical_root)) {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    let canonical = std::fs::canonicalize(&candidate).map_err(io_error)?;
    if !canonical.starts_with(&canonical_root) {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    if !std::fs::metadata(&canonical).map_err(io_error)?.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    let file = open_read_only(&canonical)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    if metadata.len() > limits::TEXT_MAX_BYTES {
        return Err(WorktreeFileReadError::TooLarge);
    }
    // Capped at the ceiling plus one byte, so a file that grows after the stat cannot drive an
    // unbounded allocation; the surplus byte proves overflow.
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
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
    let rel_path = canonical
        .strip_prefix(&canonical_root)
        .map_err(|_| WorktreeFileReadError::OutsideWorktree)?
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(WorktreeFileRead {
        language: language_of(&canonical),
        rel_path,
        text,
        truncated: false,
        line: line.map(|line| line.clamp(1, lines.max(1) as u32)),
    })
}
