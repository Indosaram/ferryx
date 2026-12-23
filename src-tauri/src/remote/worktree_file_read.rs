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
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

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
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            WorktreeFileReadError::NotFound
        }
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
#[cfg(any(windows, test))]
pub(crate) fn without_verbatim_prefix(path: &Path) -> PathBuf {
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

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum WindowsRootPrefix {
    Drive(u8),
    Unc(String, String),
}

#[cfg(any(windows, test))]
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
#[cfg(any(windows, test))]
pub(crate) fn windows_short_root_candidate(
    candidate: &Path,
    comparable_root: &Path,
) -> Option<PathBuf> {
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
pub(crate) fn path_starts_with(path: &Path, base: &Path) -> bool {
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
pub(crate) fn is_pure_relative(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let path = comparable(Path::new(input));
    !path
        .components()
        .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
}

/// Whether a failed relative read against the session root may legitimately succeed when
/// anchored at the shell's live working directory inside that root.
///
/// Only pure relative paths (no root dir or Windows drive prefix) qualify, and an
/// `OutsideWorktree` failure only qualifies when the input contains `..` (so `../a.rs`
/// from a subdirectory can resolve inside the root, whereas an escaping symlink like
/// `passwd` keeps its `403 FILE_OUTSIDE_WORKTREE` refusal instead of turning into `404`).
pub(crate) fn can_retry_from_live_cwd(input: &str, err: WorktreeFileReadError) -> bool {
    let path = comparable(Path::new(input));
    let mut has_parent = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return false,
            Component::ParentDir => has_parent = true,
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    match err {
        WorktreeFileReadError::NotFound => true,
        WorktreeFileReadError::OutsideWorktree => has_parent,
        _ => false,
    }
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

fn paths_equal(a: &Path, b: &Path) -> bool {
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
    // Refused before any filesystem access, so a path outside the root learns nothing about
    // what exists there. An absolute path may spell the root through any verified alias (e.g.
    // macOS `/var` and `/private/var`, or a symlinked workspace root).
    let matched_root: PathBuf = match allowed_roots
        .iter()
        .find(|allowed| path_starts_with(&candidate, allowed))
    {
        Some(allowed) => allowed.clone(),
        None => {
            #[cfg(windows)]
            {
                // On Windows an absolute path can spell the same root with an 8.3 short name
                // (e.g. `RUNNER~1` vs `runneradmin`). Only probe the single ancestor at the exact
                // component depth of `canonical_root` on the matching drive/UNC prefix, so UNC
                // hosts, Win32 device paths, other drives, root-relative paths, and escaping
                // symlinks below the root are never passed to `canonicalize`.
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
    let rel_path = relative_slash_path(&canonical, &canonical_root)
        .ok_or(WorktreeFileReadError::OutsideWorktree)?;
    Ok(WorktreeFileRead {
        language: language_of(&canonical),
        rel_path,
        text,
        truncated: false,
        line: if lines == 0 {
            None
        } else {
            line.map(|line| line.clamp(1, lines as u32))
        },
    })
}
