//! On-demand apparent-size measurement. Never follows links or publishes partial sizes.
use crate::{git, DirtyFile, Worktree, WorktreeManager};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const DISK_SCAN_WORKERS: usize = 8;
const DETACHED_LOG_BATCH_SIZE: usize = 256;

struct ProgressThrottle {
    interval: Duration,
    last_emitted: Option<Instant>,
}

impl ProgressThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_emitted: None,
        }
    }

    fn should_emit(&mut self, now: Instant, force: bool) -> bool {
        if force
            || self.last_emitted.map_or(true, |last| {
                now.saturating_duration_since(last) >= self.interval
            })
        {
            self.last_emitted = Some(now);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskWalkProgress {
    pub bytes: u64,
    pub files: u64,
    pub entries: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeDiskRow {
    pub worktree: Worktree,
    /// Apparent bytes, not space guaranteed to be reclaimed. None means unknown.
    pub size_bytes: Option<u64>,
    /// Committer timestamp in Unix seconds, NOT the last edit/access time.
    pub last_commit_at: Option<i64>,
    pub is_dirty: Option<bool>,
    pub dirty_files: Vec<DirtyFile>,
    pub error: Option<IpcError>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDiskProgress {
    pub completed_worktrees: usize,
    pub total_worktrees: usize,
    pub current_path: Option<PathBuf>,
    pub scanned_bytes: u64,
    pub scanned_files: u64,
    pub scanned_entries: u64,
}

pub fn check_cancelled(cancelled: &AtomicBool) -> Result<(), IpcError> {
    if cancelled.load(Ordering::Acquire) {
        Err(IpcError::new(
            IpcErrorCode::ScanCancelled,
            "Disk scan cancelled",
        ))
    } else {
        Ok(())
    }
}

fn io_error(path: &Path, error: std::io::Error) -> IpcError {
    IpcError::new(IpcErrorCode::IoError, error.to_string())
        .with_details(json!({"path": path, "kind": format!("{:?}", error.kind())}))
}

// Windows sets FILE_ATTRIBUTE_REPARSE_POINT on every entry that carries a reparse point, and
// that set is wider than "link": OneDrive "Files On-Demand" cloud placeholders and AppExecLink
// execution aliases carry it too. Only the tags that name another path -- symlinks and
// junctions/mount points -- are links; every other tagged entry is an ordinary file or directory
// whose size must still be counted. The portable fallback uses symlink_metadata's file type.
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(any(windows, test))]
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
#[cfg(any(windows, test))]
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Pure reparse classification, kept platform independent so it is testable everywhere.
#[cfg(any(windows, test))]
fn is_link_reparse_point(attributes: u32, reparse_tag: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && (reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT)
}

mod platform {
    #[cfg(windows)]
    pub fn is_link(path: &std::path::Path, metadata: &std::fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        let attributes = metadata.file_attributes();
        if attributes & super::FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return false;
        }
        match reparse_tag(path) {
            Some(tag) => super::is_link_reparse_point(attributes, tag),
            // The tag query failed. symlink_metadata resolved the same
            // FILE_ATTRIBUTE_TAG_INFO, so trust its file type instead of guessing.
            None => metadata.file_type().is_symlink(),
        }
    }

    /// Reparse tag of `path` itself, never of its target: FILE_FLAG_OPEN_REPARSE_POINT keeps the
    /// handle on the link and FILE_FLAG_BACKUP_SEMANTICS allows directories to be opened.
    #[cfg(windows)]
    fn reparse_tag(path: &std::path::Path) -> Option<u32> {
        use std::mem::{size_of, MaybeUninit};
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_TAG_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut info = MaybeUninit::<FILE_ATTRIBUTE_TAG_INFO>::zeroed();
        // SAFETY: the handle is open and owned for this call, and the buffer is a correctly
        // sized FILE_ATTRIBUTE_TAG_INFO for FileAttributeTagInfo.
        let queried = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                info.as_mut_ptr().cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if queried == 0 {
            return None;
        }
        // SAFETY: a non-zero result means the buffer was filled.
        Some(unsafe { info.assume_init() }.ReparseTag)
    }

    #[cfg(not(windows))]
    pub fn is_link(_path: &std::path::Path, metadata: &std::fs::Metadata) -> bool {
        metadata.file_type().is_symlink()
    }

    #[cfg(unix)]
    pub type DirIdentity = (u64, u64);

    #[cfg(unix)]
    pub fn dir_identity(
        _path: &std::path::Path,
        metadata: &std::fs::Metadata,
    ) -> Result<DirIdentity, ferryx_foundation::ipc_error::IpcError> {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()))
    }

    #[cfg(not(unix))]
    pub type DirIdentity = std::path::PathBuf;

    #[cfg(not(unix))]
    pub fn dir_identity(
        path: &std::path::Path,
        _metadata: &std::fs::Metadata,
    ) -> Result<DirIdentity, ferryx_foundation::ipc_error::IpcError> {
        std::fs::canonicalize(path).map_err(|error| super::io_error(path, error))
    }
}

fn check_aborted(cancelled: &AtomicBool, local_abort: &AtomicBool) -> Result<(), IpcError> {
    if cancelled.load(Ordering::Acquire) || local_abort.load(Ordering::Acquire) {
        Err(IpcError::new(
            IpcErrorCode::ScanCancelled,
            "Disk scan cancelled",
        ))
    } else {
        Ok(())
    }
}

fn scan_path_inner(
    root: &Path,
    is_excluded: &impl Fn(&Path) -> bool,
    cancelled: &AtomicBool,
    local_abort: &AtomicBool,
    mut progress: impl FnMut(DiskWalkProgress) -> Result<(), IpcError>,
) -> Result<DiskWalkProgress, IpcError> {
    let mut total = DiskWalkProgress::default();
    let mut directories: Vec<(PathBuf, fs::ReadDir)> = Vec::new();
    let mut seen: HashSet<platform::DirIdentity> = HashSet::new();
    let mut next = Some(root.to_path_buf());
    loop {
        check_aborted(cancelled, local_abort)?;
        let path = if let Some(path) = next.take() {
            path
        } else if let Some((parent, entries)) = directories.last_mut() {
            match entries.next() {
                Some(entry) => entry.map_err(|error| io_error(parent, error))?.path(),
                None => {
                    directories.pop();
                    continue;
                }
            }
        } else {
            break;
        };
        check_aborted(cancelled, local_abort)?;
        if is_excluded(&path) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
        total.entries += 1;
        if !platform::is_link(&path, &metadata) {
            if metadata.is_dir() {
                check_aborted(cancelled, local_abort)?;
                let identity = platform::dir_identity(&path, &metadata)?;
                if seen.insert(identity) {
                    check_aborted(cancelled, local_abort)?;
                    directories.push((
                        path.clone(),
                        fs::read_dir(&path).map_err(|error| io_error(&path, error))?,
                    ));
                }
            } else if metadata.is_file() {
                total.bytes = total
                    .bytes
                    .checked_add(metadata.len())
                    .ok_or_else(|| IpcError::internal("Disk size exceeds u64"))?;
                total.files += 1;
            }
        }
        progress(total.clone())?;
    }
    check_aborted(cancelled, local_abort)?;
    progress(total.clone())?;
    Ok(total)
}

/// Iterative depth-first walk keeps directory handles proportional to depth;
/// a visited-directory set (`(dev, ino)` on Unix, canonical path on Windows)
/// guards against cycles during tree changes without paying `canonicalize` per directory on Unix.
/// Cancellation is checked between every filesystem operation/entry. Individual OS
/// calls cannot be interrupted, but no subsequent traversal proceeds after cancel.
/// Nested worktree roots are excluded in O(1) via a `HashSet` so a repository row does not count
/// them twice.
pub fn scan_path(
    root: &Path,
    excluded_roots: &[PathBuf],
    cancelled: &AtomicBool,
    progress: impl FnMut(DiskWalkProgress) -> Result<(), IpcError>,
) -> Result<DiskWalkProgress, IpcError> {
    let never_abort = AtomicBool::new(false);
    if excluded_roots.is_empty() {
        scan_path_inner(root, &|_| false, cancelled, &never_abort, progress)
    } else {
        let excluded_set: HashSet<&Path> = excluded_roots.iter().map(PathBuf::as_path).collect();
        scan_path_inner(
            root,
            &|path| excluded_set.contains(path),
            cancelled,
            &never_abort,
            progress,
        )
    }
}

/// Preserve missing/prunable Git records without weakening the registry's root jail.
/// Existing paths use the manager's canonical check; missing paths validate their
/// nearest existing ancestor so a symlinked parent cannot escape the repository.
fn allowed_listing_path(manager: &WorktreeManager, path: &Path) -> Result<PathBuf, IpcError> {
    let valid = match path.to_str() {
        Some(path_str) => ferryx_core::worktree_jail::validate_lexical_components(path_str).is_ok(),
        None => {
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, Component::ParentDir))
        }
    };
    if !valid {
        return Err(
            IpcError::new(IpcErrorCode::InvalidPath, "Invalid worktree listing path")
                .with_details(json!({"path": path})),
        );
    }
    let mut ancestor = path;
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let canonical = manager
                    .canonical_allowed_path(ancestor)
                    .map_err(IpcError::from)?;
                let suffix = path
                    .strip_prefix(ancestor)
                    .expect("ancestor of listing path");
                return Ok(canonical.join(suffix));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or_else(|| io_error(path, error))?;
            }
            Err(error) => return Err(io_error(ancestor, error)),
        }
    }
}

fn commit_times(manager: &WorktreeManager) -> Result<HashMap<String, i64>, IpcError> {
    let output = git::run_git(
        manager.repo_root(),
        &[
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)",
            "refs/heads/",
        ],
    )
    .map_err(IpcError::from)?;
    output
        .lines()
        .map(|line| {
            let (branch, timestamp) = line.split_once('\t').ok_or_else(|| {
                IpcError::new(IpcErrorCode::ParseError, "Invalid commit metadata")
            })?;
            let timestamp = timestamp
                .parse::<i64>()
                .map_err(|error| IpcError::new(IpcErrorCode::ParseError, error.to_string()))?;
            Ok((branch.to_owned(), timestamp))
        })
        .collect()
}

/// Batches detached-HEAD committer timestamps into at most `ceil(N / 256)` `git log --no-walk`
/// invocations instead of one `git show` subprocess per detached worktree. Any SHA missing from
/// the batched map (e.g. a broken commit object) falls back to per-row `git show` so individual
/// error reporting is preserved verbatim.
fn detached_commit_times(
    manager: &WorktreeManager,
    worktrees: &[Worktree],
    branch_times: &HashMap<String, i64>,
    cancelled: &AtomicBool,
) -> Result<HashMap<String, i64>, IpcError> {
    let mut shas: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for worktree in worktrees {
        let has_branch_time = worktree
            .branch
            .as_ref()
            .is_some_and(|branch| branch_times.contains_key(branch));
        if !has_branch_time
            && !worktree.head.is_empty()
            && !worktree.head.chars().all(|c| c == '0')
            && seen.insert(worktree.head.as_str())
        {
            shas.push(worktree.head.as_str());
        }
    }
    let mut out = HashMap::with_capacity(shas.len());
    if shas.is_empty() {
        return Ok(out);
    }
    for chunk in shas.chunks(DETACHED_LOG_BATCH_SIZE) {
        check_cancelled(cancelled)?;
        let mut args: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
        args.push("log");
        args.push("--no-walk");
        args.push("--format=%H%x09%ct");
        args.extend_from_slice(chunk);
        if let Ok(output) = git::run_git(manager.repo_root(), &args) {
            for line in output.lines() {
                if let Some((sha, ts)) = line.split_once('\t') {
                    if let Ok(timestamp) = ts.trim().parse::<i64>() {
                        out.insert(sha.to_owned(), timestamp);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn collect_single_worktree(
    manager: &WorktreeManager,
    worktree: Worktree,
    branch_times: &HashMap<String, i64>,
    detached_times: &HashMap<String, i64>,
    all_roots: &HashSet<PathBuf>,
    cancelled: &AtomicBool,
    local_abort: &AtomicBool,
    mut on_walk_delta: impl FnMut(u64, u64, u64, u64) -> Result<(), IpcError>,
) -> Result<WorktreeDiskRow, IpcError> {
    check_aborted(cancelled, local_abort)?;
    let last_commit_at = worktree
        .branch
        .as_ref()
        .and_then(|branch| branch_times.get(branch))
        .copied()
        .or_else(|| detached_times.get(&worktree.head).copied());
    let mut row = WorktreeDiskRow {
        last_commit_at,
        worktree,
        size_bytes: None,
        is_dirty: None,
        dirty_files: Vec::new(),
        error: None,
    };
    // Detached HEADs not resolved by the batch query fall back to single-commit `git show`.
    if row.last_commit_at.is_none()
        && !row.worktree.head.is_empty()
        && !row.worktree.head.chars().all(|c| c == '0')
    {
        check_aborted(cancelled, local_abort)?;
        match git::run_git(
            manager.repo_root(),
            &["show", "-s", "--format=%ct", &row.worktree.head, "--"],
        )
        .map_err(IpcError::from)
        .and_then(|output| {
            output
                .trim()
                .parse::<i64>()
                .map_err(|error| IpcError::new(IpcErrorCode::ParseError, error.to_string()))
        }) {
            Ok(timestamp) => row.last_commit_at = Some(timestamp),
            Err(error) => row.error = Some(error),
        }
    }
    check_aborted(cancelled, local_abort)?;
    let own_root = row.worktree.path.as_path();
    let mut prev_bytes = 0u64;
    let mut prev_files = 0u64;
    let mut prev_entries = 0u64;
    let size = scan_path_inner(
        own_root,
        &|path| path != own_root && all_roots.contains(path),
        cancelled,
        local_abort,
        |walk| {
            let db = walk.bytes.saturating_sub(prev_bytes);
            let df = walk.files.saturating_sub(prev_files);
            let de = walk.entries.saturating_sub(prev_entries);
            prev_bytes = walk.bytes;
            prev_files = walk.files;
            prev_entries = walk.entries;
            on_walk_delta(db, df, de, walk.entries)
        },
    );
    match size {
        Ok(size) => row.size_bytes = Some(size.bytes),
        Err(error) if error.code == IpcErrorCode::ScanCancelled => return Err(error),
        Err(error) => row.error = Some(error),
    }
    check_aborted(cancelled, local_abort)?;
    if row.size_bytes.is_some() && !row.worktree.bare {
        match manager.check_dirty(&row.worktree.path) {
            Ok(dirty) => {
                row.is_dirty = Some(dirty.is_dirty);
                row.dirty_files = dirty.files;
            }
            Err(error) => row.error = Some(error.into()),
        }
    }
    check_aborted(cancelled, local_abort)?;
    Ok(row)
}

enum DiskWorkerMsg {
    Progress(PathBuf),
    Done(usize, WorktreeDiskRow),
    Cancelled(IpcError),
}

pub fn collect_workspace(
    manager: &WorktreeManager,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(WorkspaceDiskProgress) -> Result<(), IpcError>,
) -> Result<Vec<WorktreeDiskRow>, IpcError> {
    check_cancelled(cancelled)?;
    if !manager.git_backing().map_err(IpcError::from)? {
        return Ok(Vec::new());
    }
    let mut worktrees = Vec::new();
    for mut worktree in git::git_worktree_list(manager.repo_root()).map_err(IpcError::from)? {
        check_cancelled(cancelled)?;
        match allowed_listing_path(manager, &worktree.path) {
            Ok(path) => {
                worktree.path = path;
                worktrees.push(worktree);
            }
            // External worktrees are outside Ferryx's existing workspace boundary.
            Err(error) if error.code == IpcErrorCode::PathOutsideWorkspace => {}
            Err(error) => return Err(error),
        }
    }
    check_cancelled(cancelled)?;
    let times = commit_times(manager)?;
    let detached_times = detached_commit_times(manager, &worktrees, &times, cancelled)?;
    let all_roots: HashSet<PathBuf> = worktrees
        .iter()
        .map(|worktree| worktree.path.clone())
        .collect();
    let total_worktrees = worktrees.len();
    let mut status = WorkspaceDiskProgress {
        total_worktrees,
        ..Default::default()
    };
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);

    if total_worktrees <= 1 {
        let local_abort = AtomicBool::new(false);
        let mut rows = Vec::with_capacity(total_worktrees);
        for worktree in worktrees {
            check_cancelled(cancelled)?;
            status.current_path = Some(worktree.path.clone());
            if throttle.should_emit(Instant::now(), false) {
                progress(status.clone())?;
            }
            let row = collect_single_worktree(
                manager,
                worktree,
                &times,
                &detached_times,
                &all_roots,
                cancelled,
                &local_abort,
                |db, df, de, walk_entries| {
                    status.scanned_bytes = status.scanned_bytes.saturating_add(db);
                    status.scanned_files = status.scanned_files.saturating_add(df);
                    status.scanned_entries = status.scanned_entries.saturating_add(de);
                    if walk_entries % 256 == 0 && throttle.should_emit(Instant::now(), false) {
                        progress(status.clone())?;
                    }
                    Ok(())
                },
            )?;
            rows.push(row);
            status.completed_worktrees += 1;
            let is_final = status.completed_worktrees == status.total_worktrees;
            if throttle.should_emit(Instant::now(), is_final) {
                progress(status.clone())?;
            }
        }
        check_cancelled(cancelled)?;
        return Ok(rows);
    }

    let worker_count = total_worktrees.min(DISK_SCAN_WORKERS);
    let next_idx = AtomicUsize::new(0);
    let local_abort = AtomicBool::new(false);
    let scanned_bytes = AtomicU64::new(0);
    let scanned_files = AtomicU64::new(0);
    let scanned_entries = AtomicU64::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<DiskWorkerMsg>();
    let mut ordered: Vec<Option<WorktreeDiskRow>> = vec![None; total_worktrees];
    let mut first_error: Option<IpcError> = None;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let worktrees_ref = &worktrees;
            let times_ref = &times;
            let detached_ref = &detached_times;
            let all_roots_ref = &all_roots;
            let next_idx_ref = &next_idx;
            let local_abort_ref = &local_abort;
            let bytes_ref = &scanned_bytes;
            let files_ref = &scanned_files;
            let entries_ref = &scanned_entries;
            scope.spawn(move || loop {
                if cancelled.load(Ordering::Acquire) || local_abort_ref.load(Ordering::Acquire) {
                    break;
                }
                let idx = next_idx_ref.fetch_add(1, Ordering::Relaxed);
                if idx >= worktrees_ref.len() {
                    break;
                }
                let wt = worktrees_ref[idx].clone();
                let wt_path = wt.path.clone();
                let _ = tx.send(DiskWorkerMsg::Progress(wt_path.clone()));
                match collect_single_worktree(
                    manager,
                    wt,
                    times_ref,
                    detached_ref,
                    all_roots_ref,
                    cancelled,
                    local_abort_ref,
                    |db, df, de, walk_entries| {
                        if db > 0 {
                            bytes_ref.fetch_add(db, Ordering::Relaxed);
                        }
                        if df > 0 {
                            files_ref.fetch_add(df, Ordering::Relaxed);
                        }
                        if de > 0 {
                            entries_ref.fetch_add(de, Ordering::Relaxed);
                        }
                        if walk_entries % 256 == 0 {
                            let _ = tx.send(DiskWorkerMsg::Progress(wt_path.clone()));
                        }
                        Ok(())
                    },
                ) {
                    Ok(row) => {
                        let _ = tx.send(DiskWorkerMsg::Done(idx, row));
                    }
                    Err(error) => {
                        local_abort_ref.store(true, Ordering::Release);
                        let _ = tx.send(DiskWorkerMsg::Cancelled(error));
                        break;
                    }
                }
            });
        }
        drop(tx);

        while let Ok(msg) = rx.recv() {
            match msg {
                DiskWorkerMsg::Progress(path) => {
                    if first_error.is_some() {
                        continue;
                    }
                    status.current_path = Some(path);
                    status.scanned_bytes = scanned_bytes.load(Ordering::Relaxed);
                    status.scanned_files = scanned_files.load(Ordering::Relaxed);
                    status.scanned_entries = scanned_entries.load(Ordering::Relaxed);
                    if throttle.should_emit(Instant::now(), false) {
                        if let Err(error) = progress(status.clone()) {
                            first_error = Some(error);
                            local_abort.store(true, Ordering::Release);
                        }
                    }
                }
                DiskWorkerMsg::Done(idx, row) => {
                    ordered[idx] = Some(row);
                    status.completed_worktrees += 1;
                    if first_error.is_some() {
                        continue;
                    }
                    status.scanned_bytes = scanned_bytes.load(Ordering::Relaxed);
                    status.scanned_files = scanned_files.load(Ordering::Relaxed);
                    status.scanned_entries = scanned_entries.load(Ordering::Relaxed);
                    let is_final = status.completed_worktrees == status.total_worktrees;
                    if throttle.should_emit(Instant::now(), is_final) {
                        if let Err(error) = progress(status.clone()) {
                            first_error = Some(error);
                            local_abort.store(true, Ordering::Release);
                        }
                    }
                }
                DiskWorkerMsg::Cancelled(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    local_abort.store(true, Ordering::Release);
                }
            }
        }
    });

    if let Some(error) = first_error {
        return Err(error);
    }
    check_cancelled(cancelled)?;
    Ok(ordered.into_iter().flatten().collect())
}

#[cfg(test)]
mod reparse_point_tests {
    use super::*;

    #[test]
    fn test_reparse_point_link_classification() {
        // Real links: symlinks and junctions/mount points, always with the attribute set.
        assert!(is_link_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_SYMLINK
        ));
        assert!(is_link_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_MOUNT_POINT
        ));

        // OneDrive "Files On-Demand" placeholders and AppExecLink carry the same attribute but
        // name no other path, so they stay ordinary entries.
        assert!(!is_link_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            0x9000_001A // IO_REPARSE_TAG_CLOUD_6, a dehydrated OneDrive placeholder
        ));
        assert!(!is_link_reparse_point(
            FILE_ATTRIBUTE_REPARSE_POINT,
            0x8000_001B // IO_REPARSE_TAG_APPEXECLINK
        ));

        // The attribute bit still gates the tag: a tag without it is not a reparse point.
        assert!(!is_link_reparse_point(0, IO_REPARSE_TAG_SYMLINK));
        assert!(!is_link_reparse_point(0, 0));
    }

    #[test]
    fn progress_throttle_enforces_interval_and_always_allows_final() {
        let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);
        let t0 = Instant::now();
        assert!(
            throttle.should_emit(t0, false),
            "first progress emits immediately"
        );
        assert!(
            !throttle.should_emit(t0 + Duration::from_millis(50), false),
            "progress inside 100ms window is throttled"
        );
        assert!(
            throttle.should_emit(t0 + PROGRESS_EMIT_INTERVAL, false),
            "progress at 100ms boundary emits"
        );
        assert!(
            !throttle.should_emit(
                t0 + PROGRESS_EMIT_INTERVAL + Duration::from_millis(10),
                false
            ),
            "non-final progress shortly after emit is throttled"
        );
        assert!(
            throttle.should_emit(
                t0 + PROGRESS_EMIT_INTERVAL + Duration::from_millis(10),
                true
            ),
            "final progress is always emitted regardless of interval"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_dir_identity_uses_dev_ino_from_metadata() {
        let dir = tempfile::TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let root_meta = fs::symlink_metadata(dir.path()).unwrap();
        let sub_meta = fs::symlink_metadata(&sub).unwrap();
        let root_id = platform::dir_identity(dir.path(), &root_meta).unwrap();
        let sub_id = platform::dir_identity(&sub, &sub_meta).unwrap();
        assert_ne!(root_id, sub_id);
        let dot_meta = fs::symlink_metadata(dir.path().join(".")).unwrap();
        assert_eq!(
            root_id,
            platform::dir_identity(&dir.path().join("."), &dot_meta).unwrap()
        );
    }
}
