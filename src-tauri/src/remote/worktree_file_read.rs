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
/// canonicalized root compare component by component whichever spelling each one uses.
#[cfg(windows)]
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn comparable(path: &Path) -> PathBuf {
    without_verbatim_prefix(path)
}

#[cfg(not(windows))]
fn comparable(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// The post-open half of the jail: the descriptor actually opened must sit under the canonical
/// root. An unknown path is refused.
pub fn ensure_opened_inside(
    opened: Option<&Path>,
    canonical_root: &Path,
) -> Result<(), WorktreeFileReadError> {
    match opened {
        Some(opened) if comparable(opened).starts_with(comparable(canonical_root)) => Ok(()),
        _ => Err(WorktreeFileReadError::OutsideWorktree),
    }
}

/// macOS maps `/var`, `/tmp`, and `/etc` to `/private/{var,tmp,etc}` via root firmlinks/symlinks.
/// When `canonical_root` carries the `/private` prefix (e.g. from `SessionRoots`), an absolute
/// input spelled with the unprefixed alias (like `tempfile::tempdir()` paths) is the same root.
#[cfg(target_os = "macos")]
fn macos_symlink_alias(canonical_root: &Path) -> Option<PathBuf> {
    if ["/private/var", "/private/tmp", "/private/etc"]
        .iter()
        .any(|prefix| canonical_root.starts_with(prefix))
    {
        canonical_root
            .strip_prefix("/private")
            .ok()
            .map(|rest| Path::new("/").join(rest))
    } else {
        None
    }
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
    let comparable_candidate = comparable(&candidate);
    let macos_alias_matches = {
        #[cfg(target_os = "macos")]
        {
            macos_symlink_alias(&canonical_root)
                .is_some_and(|alias| comparable_candidate.starts_with(&alias))
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    };
    if !(comparable_candidate.starts_with(comparable(&lexical_root))
        || comparable_candidate.starts_with(comparable(&canonical_root))
        || macos_alias_matches)
    {
        #[cfg(windows)]
        {
            // On Windows an absolute path can spell the same root with an 8.3 short name
            // (e.g. `RUNNER~1` vs `runneradmin`). Canonicalize before rejecting, mapping any
            // failure to `OutsideWorktree` so callers learn nothing about paths outside.
            let Ok(canonical) = std::fs::canonicalize(&candidate) else {
                return Err(WorktreeFileReadError::OutsideWorktree);
            };
            if !comparable(&canonical).starts_with(comparable(&canonical_root)) {
                return Err(WorktreeFileReadError::OutsideWorktree);
            }
        }
        #[cfg(not(windows))]
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    let canonical = std::fs::canonicalize(&candidate).map_err(io_error)?;
    if !comparable(&canonical).starts_with(comparable(&canonical_root)) {
        return Err(WorktreeFileReadError::OutsideWorktree);
    }
    if !std::fs::metadata(&canonical).map_err(io_error)?.is_file() {
        return Err(WorktreeFileReadError::NotFound);
    }
    let file = open_read_only(&canonical)?;
    ensure_opened_inside(opened_path(&file).as_deref(), &canonical_root)?;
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
