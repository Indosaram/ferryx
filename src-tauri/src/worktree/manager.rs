use crate::worktree::git::{
    git_branch_delete, git_branch_is_ancestor_of_head, git_status_porcelain, git_worktree_add,
    git_worktree_list, git_worktree_prune, git_worktree_remove, inspect_worktree, run_git,
};
use crate::worktree::model::{
    BranchDeletionPreview, CreateWorktreeOptions, DirtyState, ExternalWorktree, OrcaWorktreeInfo,
    Worktree, WorktreeError,
};
use crate::worktree::naming;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
type PruneProbe = Box<dyn Fn(&Path, bool)>;

#[cfg(test)]
thread_local! {
    pub(crate) static PRUNE_PROBE: std::cell::RefCell<Option<PruneProbe>> = const { std::cell::RefCell::new(None) };
}

/// Strips a Windows verbatim/device prefix (`\\?\UNC\`, `\\?\`, `\\.\`) and resolves a Git-emitted
/// relative path (which uses `/` separators such as `../..` even on Windows) lexically before handing
/// the result back to `std::fs::canonicalize` (Win32 disables `..` normalization under `\\?\`).
pub(crate) fn join_git_relative_path(base: &Path, relative: &str) -> PathBuf {
    let stripped = crate::daemon::session_service::normalize_process_cwd(base);
    let mut out = match stripped
        .to_str()
        .and_then(|raw| raw.strip_prefix(r"\\.\"))
    {
        Some(rest) => PathBuf::from(rest),
        None => stripped,
    };
    let fold_backslash = cfg!(windows)
        || base
            .to_str()
            .is_some_and(|s| s.starts_with(r"\\?\") || s.starts_with(r"\\.\"));
    let split_iter: Box<dyn Iterator<Item = &str>> = if fold_backslash {
        Box::new(relative.split(['/', '\\']))
    } else {
        Box::new(relative.split('/'))
    };
    for seg in split_iter {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// Resolves the canonical main repository root when `dir` sits inside a linked Git worktree
/// whose `.git` regular file points at `<main_repo>/.git/worktrees/<entry>`.
pub(crate) fn linked_worktree_main_repo_root(dir: &Path) -> Option<PathBuf> {
    let mut cursor = Some(dir);
    while let Some(current) = cursor {
        let dot_git = current.join(".git");
        if let Ok(meta) = fs::metadata(&dot_git) {
            if meta.is_file() {
                let raw = fs::read_to_string(&dot_git).ok()?;
                let first_line = raw.lines().next()?.trim();
                let gitdir_raw = first_line.strip_prefix("gitdir:")?.trim();
                let gitdir_path = if Path::new(gitdir_raw).is_absolute() {
                    PathBuf::from(gitdir_raw)
                } else {
                    join_git_relative_path(current, gitdir_raw)
                };
                let canonical_gitdir = fs::canonicalize(&gitdir_path).ok()?;
                let worktrees_dir = canonical_gitdir.parent()?;
                if worktrees_dir.file_name().and_then(|n| n.to_str()) != Some("worktrees") {
                    return None;
                }
                let commondir_file = canonical_gitdir.join("commondir");
                let common_git_dir = if let Ok(common_raw) = fs::read_to_string(&commondir_file) {
                    let trimmed = common_raw.lines().next().unwrap_or("").trim();
                    if trimmed.is_empty() {
                        worktrees_dir.parent()?.to_path_buf()
                    } else if Path::new(trimmed).is_absolute() {
                        PathBuf::from(trimmed)
                    } else {
                        join_git_relative_path(&canonical_gitdir, trimmed)
                    }
                } else {
                    worktrees_dir.parent()?.to_path_buf()
                };
                let canonical_common = fs::canonicalize(&common_git_dir).ok()?;
                if canonical_common.file_name().and_then(|n| n.to_str()) == Some(".git") {
                    return canonical_common.parent().and_then(|p| fs::canonicalize(p).ok());
                }
                return None;
            }
            if meta.is_dir() {
                return None;
            }
        }
        cursor = current.parent();
    }
    None
}

/// Formats a worktree session ID scoped to a remote host, e.g. `"host-abc::sess-123"`.
pub fn format_host_scoped_session_id(host_id: &str, session_id: &str) -> String {
    format!("{host_id}::{session_id}")
}

/// Parses a host-scoped session ID produced by [`format_host_scoped_session_id`].
///
/// Returns `Some((host_id, session_id))` when `scoped` contains the `::` separator,
/// otherwise `None` (e.g. for raw, unscoped session IDs).
pub fn parse_host_scoped_session_id(scoped: &str) -> Option<(&str, &str)> {
    scoped.split_once("::")
}

/// A local->remote port forward for a dev server running inside a worktree on a remote host.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct DevServerPortForward {
    pub host_id: String,
    pub local_port: u16,
    pub remote_port: u16,
}

#[derive(Debug, Clone, Default)]
pub struct WriterLeaseRegistry {
    writers: Arc<Mutex<HashMap<PathBuf, String>>>,
}

impl WriterLeaseRegistry {
    fn acquire_canonical(&self, path: PathBuf, owner_id: &str) -> Result<(), WorktreeError> {
        let mut writers = self.writers.lock();
        if let Some(existing_owner) = writers.get(&path) {
            return Err(WorktreeError::WriterAlreadyActive {
                path,
                owner_id: existing_owner.clone(),
            });
        }
        writers.insert(path, owner_id.to_string());
        Ok(())
    }

    fn release_canonical(&self, path: &Path, owner_id: &str) -> Result<(), WorktreeError> {
        let mut writers = self.writers.lock();
        let Some(existing_owner) = writers.get(path) else {
            return Ok(());
        };
        if existing_owner != owner_id {
            return Err(WorktreeError::WriterLeaseOwnerMismatch {
                path: path.to_path_buf(),
                owner_id: existing_owner.clone(),
                requested_owner_id: owner_id.to_string(),
            });
        }
        writers.remove(path);
        Ok(())
    }

    fn owner_canonical(&self, path: &Path) -> Option<String> {
        self.writers.lock().get(path).cloned()
    }
}

/// Manages Git worktrees under a canonical repository root.
///
/// Every filesystem path accepted by this manager must stay inside `repo_root` after
/// canonicalization. Construction accepts either that root or any directory within it,
/// then resolves the canonical root. IPC callers should prefer identity-based resolution
/// through `WorkspaceRegistry` instead of passing paths directly.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    /// Shared by every clone so the registry's copy sees a `git init` or a removed `.git`.
    git_backing: Arc<GitBacking>,
    /// `<data>/worktree-settings.json`; `None` when no data directory resolves.
    settings_path: Option<PathBuf>,
    writer_leases: WriterLeaseRegistry,
    delete_lock: Arc<Mutex<()>>,
    dirty_snapshots: Arc<Mutex<HashMap<PathBuf, bool>>>,
    revision: Arc<std::sync::atomic::AtomicU64>,
}

/// Whether the root is a Git checkout, re-probed only when its `.git` entry appears or
/// disappears, so the steady state costs one `stat` and never a `git` subprocess.
///
/// The observation pair lives behind a mutex instead of atomics: reading the marker and
/// confirming it with `git rev-parse` must be one step, otherwise a second caller reads the
/// stale `backed` an in-flight probe on another thread has not written yet.
#[derive(Debug)]
struct GitBacking {
    observed: Mutex<GitBackingObservation>,
}

#[derive(Debug)]
struct GitBackingObservation {
    backed: bool,
    marker_present: bool,
}

impl GitBacking {
    fn new(backed: bool, marker_present: bool) -> Self {
        Self {
            observed: Mutex::new(GitBackingObservation {
                backed,
                marker_present,
            }),
        }
    }
}

/// The canonical Git top level containing `path`, or `None` outside a checkout.
fn git_top_level(path: &Path) -> Option<PathBuf> {
    let top_level = run_git(path, &["rev-parse", "--show-toplevel"]).ok()?;
    fs::canonicalize(PathBuf::from(top_level.trim())).ok()
}

/// Probes whether `path` is itself the top level of a checkout.
///
/// `Some(backed)` is a definitive answer and may be cached; `None` means the probe did not
/// complete (git unavailable, transient failure, half-written checkout) and proves nothing.
fn probe_git_backing(path: &Path) -> Option<bool> {
    git_top_level(path).map(|top_level| top_level == path)
}

/// Whether two paths denote the same location despite platform spelling differences:
/// Windows verbatim prefixes (`\\?\`, `\\.\`), `/` versus `\` separators, repeated or
/// trailing separators, and - on the case-insensitive default filesystems of macOS and
/// Windows - letter case. A missing leaf is compared through its nearest existing ancestor,
/// so a prunable record (whose checkout is already gone) still matches the managed path.
fn paths_refer_to_same_location(a: &Path, b: &Path) -> bool {
    fn identity(path: &Path) -> String {
        let raw = path.to_string_lossy();
        let text = raw.as_ref();
        let text = text
            .strip_prefix(r"\\?\")
            .or_else(|| text.strip_prefix(r"\\.\"))
            .unwrap_or(text);
        // A backslash is a legal file-name character on Unix, so only Windows folds it.
        let text = if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.to_owned()
        };
        let mut collapsed = String::with_capacity(text.len());
        let mut previous_separator = false;
        for character in text.chars() {
            if character == '/' {
                if previous_separator {
                    continue;
                }
                previous_separator = true;
            } else {
                previous_separator = false;
            }
            collapsed.push(character);
        }
        let trimmed = collapsed.trim_end_matches('/');
        let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            trimmed.to_lowercase()
        } else {
            trimmed.to_owned()
        }
    }

    fn with_existing_ancestor(path: &Path) -> PathBuf {
        if let Ok(canonical) = fs::canonicalize(path) {
            return canonical;
        }
        let mut missing: Vec<std::ffi::OsString> = Vec::new();
        let mut cursor = path;
        loop {
            let Some(name) = cursor.file_name() else {
                return path.to_path_buf();
            };
            missing.push(name.to_os_string());
            let Some(parent) = cursor.parent() else {
                return path.to_path_buf();
            };
            if let Ok(canonical) = fs::canonicalize(parent) {
                let mut rebuilt = canonical;
                for segment in missing.iter().rev() {
                    rebuilt.push(segment);
                }
                return rebuilt;
            }
            cursor = parent;
        }
    }

    identity(&with_existing_ancestor(a)) == identity(&with_existing_ancestor(b))
}

impl WorktreeManager {
    /// Creates a manager and immediately validates/canonicalizes the Git repository root.
    /// Invalid roots are programmer configuration errors; fallible callers should use `try_new`.
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        let requested = repo_root.into();
        Self::try_new(&requested).unwrap_or_else(|error| {
            panic!(
                "invalid worktree manager root '{}': {error}",
                requested.display()
            )
        })
    }

    /// A manager for a root the daemon workspace catalog already resolved, built without
    /// touching the filesystem: whether the root is a Git checkout is probed on first use
    /// (`is_git_backed`). The daemon boot lists catalog workspaces with these before its scan
    /// confirms each root.
    pub(crate) fn from_catalog_root(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            git_backing: Arc::new(GitBacking::new(false, false)),
            settings_path: naming::settings_path(),
            writer_leases: WriterLeaseRegistry::default(),
            delete_lock: Arc::new(Mutex::new(())),
            dirty_snapshots: Arc::new(Mutex::new(HashMap::new())),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_root(root: PathBuf) -> Self {
        Self {
            repo_root: root,
            git_backing: Arc::new(GitBacking::new(false, false)),
            settings_path: None,
            writer_leases: WriterLeaseRegistry::default(),
            delete_lock: Arc::new(Mutex::new(())),
            dirty_snapshots: Arc::new(Mutex::new(HashMap::new())),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub fn try_new(repo_root: impl Into<PathBuf>) -> Result<Self, WorktreeError> {
        let requested = repo_root.into();
        let canonical =
            fs::canonicalize(&requested).map_err(|_| WorktreeError::InvalidRepoRoot {
                path: requested.clone(),
            })?;
        if !canonical.is_dir() || canonical.parent().is_none() {
            return Err(WorktreeError::InvalidRepoRoot { path: canonical });
        }

        // Plain-folder mode: a non-Git directory is a valid (terminal-only)
        // workspace root; only worktree operations are unavailable.
        let (repo_root, git_backed) = match git_top_level(&canonical) {
            Some(git_root) => (git_root, true),
            None => (canonical, false),
        };
        let marker_present = repo_root.join(".git").exists();
        Ok(Self {
            repo_root,
            // `marker_present` records a marker we already confirmed: a bare `.git` entry that
            // failed the probe must be re-probed by the next `is_git_backed` call.
            git_backing: Arc::new(GitBacking::new(git_backed, git_backed && marker_present)),
            settings_path: naming::settings_path(),
            writer_leases: WriterLeaseRegistry::default(),
            delete_lock: Arc::new(Mutex::new(())),
            dirty_snapshots: Arc::new(Mutex::new(HashMap::new())),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn bump_revision(&self) -> u64 {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Uses another worktree settings file (tests and isolated QA daemons).
    pub fn with_settings_path(mut self, settings_path: Option<PathBuf>) -> Self {
        self.settings_path = settings_path;
        self
    }

    pub fn settings_path(&self) -> Option<&Path> {
        self.settings_path.as_deref()
    }

    /// Directory and branch prefix new worktrees of this repository use.
    pub fn layout(&self) -> naming::WorktreeLayout {
        naming::layout_for_repo(self.settings_path.as_deref(), &self.repo_root)
    }

    /// The branch a new worktree for `ws_id/slug` is created on.
    pub fn branch_name_for(&self, ws_id: &str, slug: &str) -> Result<String, WorktreeError> {
        Self::format_branch_name_with_prefix(
            &self.layout().branch_prefix,
            ws_id,
            slug,
            cfg!(windows),
        )
    }

    /// Every branch prefix this repository's managed worktrees may carry.
    pub fn known_branch_prefixes(&self) -> Vec<String> {
        let mut known: Vec<String> = naming::builtin_branch_prefixes()
            .map(str::to_string)
            .collect();
        for prefix in naming::configured_prefixes(self.settings_path.as_deref()) {
            if !known.contains(&prefix) {
                known.push(prefix);
            }
        }
        known
    }

    /// Parses a managed branch with every prefix this repository may use.
    pub fn parse_managed_branch(&self, branch: &str) -> Option<OrcaWorktreeInfo> {
        let known = self.known_branch_prefixes();
        naming::parse_branch(branch, known.iter().map(String::as_str))
            .map(|(ws_id, slug)| OrcaWorktreeInfo { ws_id, slug })
    }

    /// True when `branch` is the managed branch of `ws_id/slug` under any known prefix.
    pub fn is_identity_branch(&self, branch: Option<&str>, ws_id: &str, slug: &str) -> bool {
        branch
            .and_then(|branch| self.parse_managed_branch(branch))
            .is_some_and(|info| info.ws_id == ws_id && info.slug == slug)
    }

    fn managed_path_in(&self, dir: &str, ws_id: &str, slug: &str) -> PathBuf {
        let mut target = self.repo_root.join(dir).join(ws_id);
        for segment in slug.split('/') {
            target.push(segment);
        }
        target
    }

    /// Managed dirs to probe for `ws_id/slug`: this repository's layout dir first.
    fn managed_dirs(&self) -> Vec<&'static str> {
        let current = self.layout().worktree_dir;
        std::iter::once(current)
            .chain(naming::all_worktree_dirs().filter(|dir| *dir != current))
            .collect()
    }

    /// Whether this workspace root is a Git repository (worktree operations
    /// require it). Plain-folder workspaces are terminal-only. Tracks the live
    /// root: a later `git init` or a removed `.git` takes effect on the next call.
    pub fn is_git_backed(&self) -> bool {
        let marker_present = self.repo_root.join(".git").exists();
        // One guard covers the read, the probe and the write: a second caller must never
        // observe the marker change before the `backed` answer that belongs with it.
        let mut observed = self.git_backing.observed.lock();
        if observed.marker_present == marker_present {
            return observed.backed;
        }
        match probe_git_backing(&self.repo_root) {
            Some(backed) => {
                observed.backed = backed;
                observed.marker_present = marker_present;
                backed
            }
            None => {
                // Nothing was proven, so record nothing: leaving the marker unconfirmed makes
                // the next call re-probe instead of caching `backed == false` forever.
                observed.backed = false;
                observed.marker_present = false;
                false
            }
        }
    }

    fn require_git_backed(&self) -> Result<(), WorktreeError> {
        if self.is_git_backed() {
            Ok(())
        } else {
            Err(WorktreeError::NotAGitRepository {
                path: self.repo_root.clone(),
            })
        }
    }

    fn validate_path_components(&self, path: &Path) -> Result<(), WorktreeError> {
        if !path.is_absolute() {
            return Err(WorktreeError::InvalidPath {
                path: path.to_path_buf(),
                reason: "path must be absolute".into(),
            });
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(WorktreeError::InvalidPath {
                path: path.to_path_buf(),
                reason: "parent traversal ('..') is forbidden".into(),
            });
        }
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            if name.starts_with('-') {
                return Err(WorktreeError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "path component cannot start with a dash".into(),
                });
            }
            if name.chars().any(char::is_control) {
                return Err(WorktreeError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "path component cannot contain control characters".into(),
                });
            }
        }
        Ok(())
    }

    fn ensure_canonical_inside_root(
        &self,
        original: &Path,
        canonical: PathBuf,
    ) -> Result<PathBuf, WorktreeError> {
        if canonical == self.repo_root || canonical.starts_with(&self.repo_root) {
            Ok(canonical)
        } else {
            Err(WorktreeError::PathOutsideWorkspace {
                path: original.to_path_buf(),
                root: self.repo_root.clone(),
            })
        }
    }

    pub fn canonical_allowed_path(&self, path: &Path) -> Result<PathBuf, WorktreeError> {
        self.validate_path_components(path)?;
        let canonical = fs::canonicalize(path).map_err(|_| WorktreeError::WorktreeNotFound {
            path: path.to_path_buf(),
        })?;
        self.ensure_canonical_inside_root(path, canonical)
    }

    fn validate_new_worktree_path(&self, path: &Path) -> Result<(), WorktreeError> {
        self.validate_path_components(path)?;
        if !path.starts_with(&self.repo_root) {
            return Err(WorktreeError::PathOutsideWorkspace {
                path: path.to_path_buf(),
                root: self.repo_root.clone(),
            });
        }

        let mut ancestor = path.parent().ok_or_else(|| WorktreeError::InvalidPath {
            path: path.to_path_buf(),
            reason: "worktree target has no parent".into(),
        })?;
        while !ancestor.exists() {
            ancestor = ancestor
                .parent()
                .ok_or_else(|| WorktreeError::InvalidPath {
                    path: path.to_path_buf(),
                    reason: "worktree target has no existing ancestor".into(),
                })?;
        }
        let canonical_ancestor = fs::canonicalize(ancestor)?;
        self.ensure_canonical_inside_root(path, canonical_ancestor)?;
        Ok(())
    }

    fn canonical_worktree_path(&self, path: &Path) -> Result<PathBuf, WorktreeError> {
        self.canonical_allowed_path(path)
    }

    /// The managed path of `ws_id/slug`: an existing checkout in any managed dir (current or
    /// legacy) wins, otherwise the location a new worktree is created at.
    pub fn worktree_path_for(&self, ws_id: &str, slug: &str) -> Result<PathBuf, WorktreeError> {
        Self::format_branch_name(ws_id, slug)?;
        let dirs = self.managed_dirs();
        let target = dirs
            .iter()
            .map(|dir| self.managed_path_in(dir, ws_id, slug))
            .find(|candidate| fs::symlink_metadata(candidate).is_ok())
            .unwrap_or_else(|| self.managed_path_in(dirs[0], ws_id, slug));
        self.validate_new_worktree_path(&target)?;
        Ok(target)
    }

    pub fn acquire_writer(
        &self,
        worktree_path: &Path,
        owner_id: &str,
    ) -> Result<(), WorktreeError> {
        let _delete_guard = self.delete_lock.lock();
        let canonical = self.canonical_worktree_path(worktree_path)?;
        self.writer_leases.acquire_canonical(canonical, owner_id)
    }

    pub fn release_writer(
        &self,
        worktree_path: &Path,
        owner_id: &str,
    ) -> Result<(), WorktreeError> {
        let canonical = self.canonical_worktree_path(worktree_path)?;
        self.writer_leases.release_canonical(&canonical, owner_id)
    }

    pub fn writer_owner(&self, worktree_path: &Path) -> Result<Option<String>, WorktreeError> {
        let canonical = self.canonical_worktree_path(worktree_path)?;
        Ok(self.writer_leases.owner_canonical(&canonical))
    }

    /// Branch for `ws_id/slug` under the default Ferryx prefix. Creation uses the repository's
    /// prefix through [`Self::branch_name_for`]; this static form also validates an identity.
    pub fn format_branch_name(ws_id: &str, slug: &str) -> Result<String, WorktreeError> {
        Self::format_branch_name_platform(ws_id, slug, cfg!(windows))
    }

    pub fn format_branch_name_platform(
        ws_id: &str,
        slug: &str,
        is_windows: bool,
    ) -> Result<String, WorktreeError> {
        Self::format_branch_name_with_prefix(naming::DEFAULT_BRANCH_PREFIX, ws_id, slug, is_windows)
    }

    pub fn format_branch_name_with_prefix(
        prefix: &str,
        ws_id: &str,
        slug: &str,
        is_windows: bool,
    ) -> Result<String, WorktreeError> {
        naming::validate_branch_prefix(prefix).map_err(|error| WorktreeError::InvalidNamespace {
            reason: error.reason,
        })?;
        let ws_id = ws_id.trim();
        let slug = slug.trim();
        if ws_id.is_empty() {
            return Err(WorktreeError::InvalidNamespace {
                reason: "Workspace ID cannot be empty".into(),
            });
        }
        if slug.is_empty() {
            return Err(WorktreeError::InvalidNamespace {
                reason: "Slug cannot be empty".into(),
            });
        }
        if ws_id.contains('/') {
            return Err(WorktreeError::InvalidNamespace {
                reason: "Workspace ID cannot contain '/'".into(),
            });
        }
        Self::validate_ref_component_platform(ws_id, "workspace ID", is_windows)?;
        Self::validate_ref_component_platform(slug, "slug", is_windows)?;
        Ok(format!("{prefix}/{ws_id}/{slug}"))
    }

    /// Parses a managed branch under the current, legacy or any configured prefix.
    pub fn parse_branch_name(branch: &str) -> Option<OrcaWorktreeInfo> {
        naming::parse_known_branch(branch).map(|(ws_id, slug)| OrcaWorktreeInfo { ws_id, slug })
    }

    pub fn is_windows_reserved_segment(segment: &str) -> bool {
        let stem = segment.split('.').next().unwrap_or(segment).trim();
        let lower = stem.to_ascii_lowercase();
        match lower.as_str() {
            "con" | "prn" | "aux" | "nul" | "conin$" | "conout$" => return true,
            _ => {}
        }
        if lower.starts_with("com") || lower.starts_with("lpt") {
            let suffix = &stem[3..];
            match suffix {
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³" => {
                    return true
                }
                _ => {}
            }
        }
        false
    }

    pub fn validate_ref_component_platform(
        component: &str,
        label: &str,
        is_windows: bool,
    ) -> Result<(), WorktreeError> {
        if component.contains("..") || component.contains("//") || component.contains("@{") {
            return Err(WorktreeError::InvalidNamespace {
                reason: format!("{label} cannot contain '..', '//', or '@{{'"),
            });
        }

        for segment in component.split('/') {
            if segment.is_empty()
                || segment.starts_with('.')
                || segment.ends_with('.')
                || segment.starts_with('-')
            {
                return Err(WorktreeError::InvalidNamespace {
                    reason: format!(
                        "{label} path segments cannot be empty or start/end with '.', or start with '-'"
                    ),
                });
            }
            if segment.ends_with(".lock") {
                return Err(WorktreeError::InvalidNamespace {
                    reason: format!("{label} cannot end with '.lock'"),
                });
            }
            if is_windows && Self::is_windows_reserved_segment(segment) {
                return Err(WorktreeError::InvalidNamespace {
                    reason: format!(
                        "{label} path segment '{segment}' is a reserved Windows device name"
                    ),
                });
            }
            for ch in segment.chars() {
                if ch.is_ascii_control()
                    || ch.is_whitespace()
                    || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
                {
                    return Err(WorktreeError::InvalidNamespace {
                        reason: format!("{label} contains invalid character '{ch}'"),
                    });
                }
                if is_windows && matches!(ch, '<' | '>' | '"' | '|') {
                    return Err(WorktreeError::InvalidNamespace {
                        reason: format!("{label} contains invalid character '{ch}' on Windows"),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn create_worktree(
        &self,
        options: CreateWorktreeOptions,
    ) -> Result<Worktree, WorktreeError> {
        self.require_git_backed()?;
        let branch_name = self.branch_name_for(&options.ws_id, &options.slug)?;
        self.validate_new_worktree_path(&options.path)?;
        if options.path.exists() {
            self.canonical_allowed_path(&options.path)?;
            return Err(WorktreeError::WorktreeAlreadyExists { path: options.path });
        }

        // Resolve before creating even parent directories; never pass an option-like ref.
        let base = options.base_ref.as_deref().unwrap_or("HEAD");
        if base.is_empty() || base.starts_with('-') || base.chars().any(char::is_control) {
            return Err(WorktreeError::InvalidNamespace {
                reason: "Invalid base ref".into(),
            });
        }
        let commit = run_git(
            &self.repo_root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )?;
        let parent = options
            .path
            .parent()
            .ok_or_else(|| WorktreeError::InvalidPath {
                path: options.path.clone(),
                reason: "worktree target has no parent".into(),
            })?;
        fs::create_dir_all(parent)?;
        let canonical_parent = fs::canonicalize(parent)?;
        self.ensure_canonical_inside_root(&options.path, canonical_parent)?;
        self.exclude_from_status(&options.path);

        // A branch left behind by a removed worktree makes `worktree add -b` fail with a bare
        // git error; report it as the typed collision so callers can pick another slug.
        let branch_ref = format!("refs/heads/{branch_name}");
        if run_git(
            &self.repo_root,
            &["show-ref", "--verify", "--quiet", "--end-of-options", &branch_ref],
        )
        .is_ok()
        {
            return Err(WorktreeError::BranchAlreadyExists {
                branch: branch_name,
            });
        }
        git_worktree_add(
            &self.repo_root,
            &options.path,
            &branch_name,
            Some(commit.trim()),
        )?;

        let target_canonical = self.canonical_allowed_path(&options.path)?;
        let result = inspect_worktree(&target_canonical).unwrap_or_else(|_| Worktree {
            path: target_canonical,
            head: String::new(),
            branch: Some(format!("refs/heads/{branch_name}")),
            bare: false,
            detached: false,
            locked: None,
            prunable: None,
        });
        self.bump_revision();
        Ok(result)
    }

    /// Best-effort: lists the managed worktree dir that holds `worktree_path` (and any legacy
    /// managed dir present) in the repository's `info/exclude`, so new checkouts never show up in
    /// the user's `git status`. A failure is logged and never blocks creation.
    fn exclude_from_status(&self, worktree_path: &Path) {
        let Ok(relative) = worktree_path.strip_prefix(&self.repo_root) else {
            return;
        };
        let Some(top) = relative
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
        else {
            return;
        };
        // Only the top-level managed dir is excluded; an ad hoc path elsewhere in the repo is
        // left visible rather than hiding it whole.
        let current = if naming::is_worktree_dir(top) {
            top.to_string()
        } else {
            relative.to_string_lossy().replace('\\', "/")
        };
        let result = run_git(&self.repo_root, &["rev-parse", "--git-common-dir"])
            .map_err(|error| error.to_string())
            .and_then(|common| {
                let file = naming::exclude_file(&self.repo_root, &common);
                let patterns = naming::managed_exclude_patterns(&self.repo_root, &current);
                naming::ensure_excluded(&file, &patterns)
                    .map_err(|error| format!("{}: {error}", file.display()))
            });
        if let Err(error) = result {
            tracing::warn!(
                target: "worktree",
                kind = "worktree_exclude_failed",
                repo = %self.repo_root.display(),
                error = %error,
                "could not add managed worktree dir to info/exclude"
            );
        }
    }

    pub fn list_worktrees(&self) -> Result<Vec<Worktree>, WorktreeError> {
        if !self.is_git_backed() {
            return Ok(Vec::new());
        }
        let worktrees = git_worktree_list(&self.repo_root)?;
        Ok(worktrees
            .into_iter()
            .filter_map(|mut wt| {
                let canonical = self.canonical_allowed_path(&wt.path).ok()?;
                wt.path = canonical;
                Some(wt)
            })
            .collect())
    }

    /// Live worktrees Git records for this repository whose checkout sits outside the root jail,
    /// such as ones Orca creates under `~/orca/workspaces`. They never join this workspace; the UI
    /// asks the user whether to import each as its own project. Only `git worktree list` is read;
    /// other tools' metadata files are never opened.
    pub fn list_external_worktrees(&self) -> Result<Vec<ExternalWorktree>, WorktreeError> {
        if !self.is_git_backed() {
            return Ok(Vec::new());
        }
        let worktrees = git_worktree_list(&self.repo_root)?;
        Ok(worktrees
            .into_iter()
            .filter(|wt| !wt.bare && wt.prunable.is_none())
            .filter_map(|mut wt| {
                let canonical = fs::canonicalize(&wt.path).ok()?;
                if !canonical.is_dir() {
                    return None;
                }
                if self
                    .ensure_canonical_inside_root(&wt.path, canonical.clone())
                    .is_ok()
                {
                    return None;
                }
                wt.path = canonical;
                Some(ExternalWorktree::new(wt))
            })
            .collect())
    }

    pub fn find_worktree(&self, path: &Path) -> Result<Option<Worktree>, WorktreeError> {
        let target_canonical = self.canonical_allowed_path(path)?;
        for wt in self.list_worktrees()? {
            if wt.path == target_canonical {
                return Ok(Some(wt));
            }
        }
        Ok(None)
    }

    /// Resolves any existing non-bare, non-prunable Git worktree recorded for this repository
    /// (including external/sibling checkouts outside `repo_root`) by exact checkout path.
    /// Arbitrary directories not present in `git worktree list` are rejected.
    pub fn resolve_registered_worktree_path(&self, target: &Path) -> Result<PathBuf, WorktreeError> {
        let canonical = fs::canonicalize(target).map_err(|_| WorktreeError::WorktreeNotFound {
            path: target.to_path_buf(),
        })?;
        if !canonical.is_dir() {
            return Err(WorktreeError::WorktreeNotFound {
                path: target.to_path_buf(),
            });
        }
        let canonical_repo_root =
            fs::canonicalize(&self.repo_root).unwrap_or_else(|_| self.repo_root.clone());
        if canonical == canonical_repo_root {
            return Ok(canonical);
        }
        if !self.is_git_backed() {
            return Err(WorktreeError::WorktreeNotFound {
                path: target.to_path_buf(),
            });
        }
        for wt in git_worktree_list(&self.repo_root)? {
            if wt.bare || wt.prunable.is_some() {
                continue;
            }
            if let Ok(wt_canonical) = fs::canonicalize(&wt.path) {
                if wt_canonical == canonical && wt_canonical.is_dir() {
                    return Ok(canonical);
                }
            }
        }
        Err(WorktreeError::WorktreeNotFound {
            path: target.to_path_buf(),
        })
    }

    /// Returns the deepest registered non-bare Git worktree root of this repository that contains
    /// `target_cwd` (including external/sibling checkouts outside `repo_root`).
    pub fn resolve_registered_worktree_ancestor(&self, target_cwd: &Path) -> Option<PathBuf> {
        let canonical = fs::canonicalize(target_cwd).ok()?;
        if !canonical.is_dir() || !self.is_git_backed() {
            return None;
        }
        let mut best: Option<PathBuf> = None;
        for wt in git_worktree_list(&self.repo_root).ok()? {
            if wt.bare || wt.prunable.is_some() {
                continue;
            }
            let Ok(wt_canonical) = fs::canonicalize(&wt.path) else {
                continue;
            };
            if wt_canonical.is_dir() && canonical.starts_with(&wt_canonical) {
                let replace = best
                    .as_ref()
                    .is_none_or(|prev| wt_canonical.as_os_str().len() > prev.as_os_str().len());
                if replace {
                    best = Some(wt_canonical);
                }
            }
        }
        best
    }

    pub fn find_worktree_by_slug(
        &self,
        ws_id: &str,
        slug: &str,
    ) -> Result<Option<Worktree>, WorktreeError> {
        Self::format_branch_name(ws_id, slug)?;
        // Collect the candidates that exist and are inside the root jail first, so a miss costs no
        // git call at all.
        let mut candidates = Vec::new();
        for dir in self.managed_dirs() {
            let target = self.managed_path_in(dir, ws_id, slug);
            if !target.exists() {
                continue;
            }
            match self.canonical_allowed_path(&target) {
                Ok(path) => candidates.push(path),
                Err(WorktreeError::PathOutsideWorkspace { .. })
                | Err(WorktreeError::WorktreeNotFound { .. }) => continue,
                Err(error) => return Err(error),
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        // One `git worktree list --porcelain` covers every candidate. Probing each one with
        // `inspect_worktree` instead costs two git subprocesses per managed dir (measured
        // 110-160 ms each on a warm cache) and is paid on every worktree-backed terminal spawn.
        // A listing failure falls back to per-candidate inspection so behaviour is unchanged when
        // the repository itself cannot be listed.
        let listed = self.list_worktrees().ok();
        if let Some(listed) = &listed {
            for canonical in &candidates {
                if let Some(worktree) = listed.iter().find(|worktree| worktree.path == *canonical) {
                    return Ok(Some(worktree.clone()));
                }
            }
        }
        // Git does not record one of these directories as a worktree (for example a checkout whose
        // admin files were removed). Inspect them directly so the error behaviour is unchanged.
        for canonical in &candidates {
            match inspect_worktree(canonical) {
                Ok(worktree) => return Ok(Some(worktree)),
                Err(WorktreeError::GitError { .. }) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    pub fn check_dirty(&self, worktree_path: &Path) -> Result<DirtyState, WorktreeError> {
        self.require_git_backed()?;
        let canonical = self.canonical_worktree_path(worktree_path)?;
        let output = run_git(&canonical, &["status", "--porcelain=v1", "-z"])?;
        let mut fields = output.split('\0').filter(|field| !field.is_empty());
        let mut files = Vec::new();
        while let Some(field) = fields.next() {
            if field.len() < 4 || !field.is_char_boundary(3) || field.as_bytes()[2] != b' ' {
                return Err(WorktreeError::ParseError("Invalid status record".into()));
            }
            let status_code = field[..2].to_owned();
            let path = field[3..].to_owned();
            // In -z mode rename/copy destinations come first, followed by the source.
            if status_code.contains(['R', 'C']) && fields.next().is_none() {
                return Err(WorktreeError::ParseError("Missing rename source".into()));
            }
            files.push(crate::worktree::DirtyFile { status_code, path });
        }
        Ok(DirtyState::dirty(files))
    }

    /// Deletion-only resolution; ordinary consumers still require existing paths.
    pub(crate) fn deletion_record(&self, path: &Path) -> Result<Worktree, WorktreeError> {
        match fs::symlink_metadata(path) {
            Ok(_) => {
                return self
                    .find_worktree(path)?
                    .ok_or_else(|| WorktreeError::WorktreeNotFound { path: path.into() })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.validate_new_worktree_path(path)?;
        let mut ancestor = path.parent().unwrap();
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => {
                    self.canonical_allowed_path(ancestor)?;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ancestor = ancestor.parent().unwrap()
                }
                Err(error) => return Err(error.into()),
            }
        }
        for record in git_worktree_list(&self.repo_root)? {
            if !paths_refer_to_same_location(&record.path, path) || record.prunable.is_none() {
                continue;
            }
            if let Some(info) = record.orca_info() {
                Self::format_branch_name(&info.ws_id, &info.slug)?;
                let managed = naming::all_worktree_dirs().any(|dir| {
                    paths_refer_to_same_location(
                        &self.managed_path_in(dir, &info.ws_id, &info.slug),
                        path,
                    )
                });
                if managed {
                    return Ok(record);
                }
            }
        }
        Err(WorktreeError::WorktreeNotFound { path: path.into() })
    }

    pub fn observe_dirty_state(
        &self,
        worktree_path: &Path,
    ) -> Result<(DirtyState, bool), WorktreeError> {
        let canonical = self.canonical_worktree_path(worktree_path)?;
        let state = git_status_porcelain(&canonical)?;
        let previous = self
            .dirty_snapshots
            .lock()
            .insert(canonical, state.is_dirty);
        let changed = matches!(previous, Some(previous_dirty) if previous_dirty != state.is_dirty);
        Ok((state, changed))
    }

    pub fn is_dirty(&self, worktree_path: &Path) -> Result<bool, WorktreeError> {
        self.check_dirty(worktree_path).map(|state| state.is_dirty)
    }

    fn ensure_no_writer(&self, worktree_path: &Path) -> Result<(), WorktreeError> {
        let canonical = self.canonical_worktree_path(worktree_path)?;
        if let Some(owner_id) = self.writer_leases.owner_canonical(&canonical) {
            return Err(WorktreeError::WriterAlreadyActive {
                path: canonical,
                owner_id,
            });
        }
        Ok(())
    }

    /// The single deletion critical section. The status probe runs here and only here, so one
    /// removal never runs `git status` twice; `reject_dirty` decides whether a dirty checkout
    /// aborts (safe delete) or is removed anyway (destructive delete).
    fn remove_worktree_locked(
        &self,
        worktree_path: &Path,
        force: bool,
        reject_dirty: bool,
    ) -> Result<bool, WorktreeError> {
        let canonical = self.deletion_record(worktree_path)?.path;
        let missing = !canonical.try_exists()?;
        if let Some(owner_id) = self.writer_leases.owner_canonical(&canonical) {
            return Err(WorktreeError::WriterAlreadyActive {
                path: canonical,
                owner_id,
            });
        }
        let dirty_state = if missing {
            DirtyState::clean()
        } else {
            self.check_dirty(&canonical)?
        };
        if reject_dirty && dirty_state.is_dirty {
            let count = dirty_state.files.len();
            let files = dirty_state
                .files
                .into_iter()
                .map(|file| file.path)
                .collect();
            return Err(WorktreeError::DirtyWorktree {
                path: canonical,
                count,
                files,
            });
        }

        git_worktree_remove(&self.repo_root, &canonical, force)?;
        self.dirty_snapshots.lock().remove(&canonical);
        self.bump_revision();
        // Missing-checkout repair is targeted: leave other stale records alone.
        // Ordinary deletion retains the metadata-cleanup followthrough contract.
        if !missing {
            #[cfg(test)]
            PRUNE_PROBE.with(|probe| {
                if let Some(probe) = probe.borrow().as_ref() {
                    probe(&self.repo_root, true);
                }
            });
            let prune = git_worktree_prune(&self.repo_root);
            #[cfg(test)]
            PRUNE_PROBE.with(|probe| {
                if let Some(probe) = probe.borrow_mut().take() {
                    probe(&self.repo_root, false);
                }
            });
            prune.map_err(|source| WorktreeError::WorktreeRemovedPruneFailed {
                path: canonical,
                source: Box::new(source),
            })?;
        }
        Ok(true)
    }

    pub fn remove_worktree(&self, worktree_path: &Path, force: bool) -> Result<(), WorktreeError> {
        let _delete_guard = self.delete_lock.lock();
        // Keep the existing-path and writer contracts ahead of the dirty gate; the gate
        // itself runs once inside `remove_worktree_locked`.
        let canonical = self.canonical_worktree_path(worktree_path)?;
        self.ensure_no_writer(&canonical)?;
        // `force` only reaches `git worktree remove`; a dirty checkout is always refused here,
        // so callers that want a dirty removal use the destructive delete path.
        self.remove_worktree_locked(worktree_path, force, true)
            .map(|_| ())
    }

    pub fn safe_delete(&self, worktree_path: &Path) -> Result<(), WorktreeError> {
        self.remove_worktree(worktree_path, false)
    }

    pub(crate) fn branch_is_merged(&self, branch: &str) -> Result<bool, WorktreeError> {
        git_branch_is_ancestor_of_head(&self.repo_root, branch)
    }

    pub fn branch_deletion_preview(
        &self,
        worktree_path: &Path,
    ) -> Result<BranchDeletionPreview, WorktreeError> {
        let existing = self.deletion_record(worktree_path)?;
        let missing = !existing.path.try_exists()?;
        let dirty_state = if missing {
            DirtyState::clean()
        } else {
            self.check_dirty(&existing.path)?
        };
        let branch = existing
            .branch_short_name()
            .ok_or_else(|| WorktreeError::ParseError("Detached worktree has no branch".into()))?
            .to_string();
        let mut preview = self.branch_deletion_preview_for_ref(&branch)?;
        preview.dirty_state = dirty_state;
        preview.missing = missing;
        Ok(preview)
    }

    /// Repository-ref inspection does not require a linked checkout to exist.
    /// Callers must first validate the managed identity and its path jail.
    pub(crate) fn branch_deletion_preview_for_ref(
        &self,
        branch: &str,
    ) -> Result<BranchDeletionPreview, WorktreeError> {
        let branch = branch.to_owned();
        let head = run_git(
            &self.repo_root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        )?
        .trim()
        .to_owned();
        let merged = self.branch_is_merged(&branch)?;
        let upstream = run_git(
            &self.repo_root,
            &[
                "rev-parse",
                "--abbrev-ref",
                &format!("{branch}@{{upstream}}"),
            ],
        )
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

        let (ahead, behind) = if let Some(upstream_ref) = upstream.as_deref() {
            let counts = run_git(
                &self.repo_root,
                &[
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("{upstream_ref}...{branch}"),
                ],
            )?;
            let mut values = counts.split_whitespace();
            let behind = values.next().and_then(|value| value.parse::<u64>().ok());
            let ahead = values.next().and_then(|value| value.parse::<u64>().ok());
            (ahead, behind)
        } else {
            (None, None)
        };

        Ok(BranchDeletionPreview {
            // Ref-only inspection has no checkout state; path-aware callers fill it in.
            dirty_state: DirtyState::clean(),
            missing: true,
            branch,
            head,
            upstream,
            merged,
            ahead,
            behind,
        })
    }

    fn delete_worktree_and_branch_inner(
        &self,
        worktree_path: &Path,
        delete_branch: bool,
        destructive: bool,
    ) -> Result<bool, WorktreeError> {
        let _delete_guard = self.delete_lock.lock();
        let record = self.deletion_record(worktree_path)?;
        if let Some(owner_id) = self.writer_leases.owner_canonical(&record.path) {
            return Err(WorktreeError::WriterAlreadyActive {
                path: record.path,
                owner_id,
            });
        }

        let branch = if delete_branch {
            let preview = self.branch_deletion_preview(worktree_path)?;
            if !destructive && !preview.merged {
                return Err(WorktreeError::UnmergedBranch {
                    branch: preview.branch,
                    head: preview.head,
                });
            }
            Some(preview.branch)
        } else {
            None
        };

        let pruned = self.remove_worktree_locked(worktree_path, destructive, !destructive)?;
        if let Some(branch) = branch {
            git_branch_delete(&self.repo_root, &branch, destructive)?;
        }
        Ok(pruned)
    }

    pub(crate) fn delete_worktree_and_branch_with_prune_status(
        &self,
        worktree_path: &Path,
        delete_branch: bool,
        destructive: bool,
    ) -> Result<bool, WorktreeError> {
        self.delete_worktree_and_branch_inner(worktree_path, delete_branch, destructive)
    }

    pub fn delete_worktree_and_branch(
        &self,
        worktree_path: &Path,
        delete_branch: bool,
    ) -> Result<(), WorktreeError> {
        self.delete_worktree_and_branch_inner(worktree_path, delete_branch, false)
            .map(|_| ())
    }

    pub fn delete_worktree_and_branch_destructive(
        &self,
        worktree_path: &Path,
        delete_branch: bool,
    ) -> Result<(), WorktreeError> {
        self.delete_worktree_and_branch_inner(worktree_path, delete_branch, true)
            .map(|_| ())
    }
}

#[cfg(test)]
mod host_scoped_session_id_tests {
    use super::*;

    #[test]
    fn test_host_scoped_worktree_session_id() {
        // Round-trip: format then parse recovers the original host/session IDs.
        let scoped = format_host_scoped_session_id("host-abc", "sess-123");
        assert_eq!(scoped, "host-abc::sess-123");
        assert_eq!(
            parse_host_scoped_session_id(&scoped),
            Some(("host-abc", "sess-123"))
        );

        // Session IDs may themselves contain "::"; splitn(2, ..) keeps the remainder intact.
        let nested = format_host_scoped_session_id("host-1", "sess::with::colons");
        assert_eq!(nested, "host-1::sess::with::colons");
        assert_eq!(
            parse_host_scoped_session_id(&nested),
            Some(("host-1", "sess::with::colons"))
        );

        // Invalid / unscoped strings (no "::" separator) return None.
        assert_eq!(parse_host_scoped_session_id("raw-session-id"), None);
        assert_eq!(parse_host_scoped_session_id(""), None);
        assert_eq!(parse_host_scoped_session_id("no-separator-here"), None);

        // DevServerPortForward serializes and deserializes losslessly.
        let forward = DevServerPortForward {
            host_id: "host-abc".to_string(),
            local_port: 4200,
            remote_port: 3000,
        };
        let json = serde_json::to_string(&forward).expect("serialize DevServerPortForward");
        let round_tripped: DevServerPortForward =
            serde_json::from_str(&json).expect("deserialize DevServerPortForward");
        assert_eq!(forward, round_tripped);
    }
}

#[cfg(test)]
mod git_backing_and_delete_tests {
    use super::*;
    use crate::worktree::git::with_git_observer;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        crate::worktree::git::run_git(dir, args).expect("git command");
    }

    fn repo_with_commit() -> (TempDir, WorktreeManager) {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        git(root, &["init"]);
        git(root, &["config", "user.name", "Orca Test"]);
        git(root, &["config", "user.email", "test@orca.dev"]);
        fs::write(root.join("README.md"), "# Test\n").expect("write README");
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "Initial commit"]);
        let settings = root.join(".git").join("ferryx-test-worktree-settings.json");
        let manager = WorktreeManager::new(root).with_settings_path(Some(settings));
        (dir, manager)
    }

    fn count_status_calls<T>(work: impl FnOnce() -> T) -> (T, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let result = with_git_observer(
            Arc::new(move |_cwd: &Path, args: &[&str]| {
                if args.first() == Some(&"status") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }),
            work,
        );
        (result, calls.load(Ordering::SeqCst))
    }

    #[test]
    fn concurrent_is_git_backed_after_a_later_git_init_agrees() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let manager = WorktreeManager::try_new(root).expect("plain folder registers");
        assert!(!manager.is_git_backed());

        git(root, &["init"]);

        // Every racing caller must observe the initialized repository. The first caller runs
        // the probe; the rest must not read the pre-probe `backed` value it replaced.
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let manager = manager.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    manager.is_git_backed()
                })
            })
            .collect();
        for handle in handles {
            assert!(
                handle.join().expect("probe thread"),
                "a concurrent caller must not read a stale `backed == false`"
            );
        }
    }

    #[test]
    fn a_transient_probe_failure_does_not_poison_later_probes() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        // A `.git` entry git cannot read: the marker exists, so the probe itself fails.
        fs::write(root.join(".git"), "not a gitdir\n").expect("write marker");
        let manager = WorktreeManager::try_new(root).expect("plain folder registers");
        assert!(!manager.is_git_backed(), "an unreadable marker is not a checkout");
        assert!(!manager.is_git_backed(), "the failure is repeatable");

        fs::remove_file(root.join(".git")).expect("remove marker");
        git(root, &["init"]);
        assert!(
            manager.is_git_backed(),
            "a failed probe must not be cached as a permanent plain folder"
        );
    }

    #[test]
    fn paths_refer_to_same_location_folds_separators_and_trailing_slashes() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        fs::create_dir_all(root.join("nested/worktree")).expect("mkdir");

        let exact = root.join("nested/worktree");
        assert!(paths_refer_to_same_location(&exact, &exact));
        assert!(paths_refer_to_same_location(
            &exact,
            &PathBuf::from(format!("{}/", exact.display()))
        ));
        assert!(paths_refer_to_same_location(
            &exact,
            &root.join("nested/./worktree")
        ));

        // A missing leaf (a pruned checkout) matches through its nearest existing ancestor.
        let missing = root.join("nested/worktree/gone");
        assert!(paths_refer_to_same_location(
            &missing,
            &root.join("nested/./worktree/gone")
        ));

        assert!(!paths_refer_to_same_location(&exact, &root.join("nested/other")));
    }

    #[test]
    fn paths_refer_to_same_location_strips_windows_verbatim_prefixes() {
        let plain = PathBuf::from(r"C:\repo\wt\feature");
        assert!(paths_refer_to_same_location(
            &PathBuf::from(r"\\?\C:\repo\wt\feature"),
            &plain
        ));
        assert!(paths_refer_to_same_location(
            &PathBuf::from(r"\\.\C:\repo\wt\feature"),
            &plain
        ));

        // Only the case-insensitive default filesystems fold letter case.
        let folded = paths_refer_to_same_location(
            Path::new("/Repo/WT/Feature"),
            Path::new("/repo/wt/feature/"),
        );
        assert_eq!(folded, cfg!(any(target_os = "macos", target_os = "windows")));
    }

    #[test]
    fn safe_delete_probes_dirty_state_once() {
        let (_dir, manager) = repo_with_commit();
        let path = manager.worktree_path_for("ws", "clean").expect("path");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws", "clean", &path))
            .expect("create worktree");

        let (result, status_calls) = count_status_calls(|| manager.safe_delete(&path));
        result.expect("safe delete of a clean worktree");
        assert_eq!(
            status_calls, 1,
            "one removal must run git status exactly once"
        );
        assert!(!path.exists());
    }

    #[test]
    fn safe_delete_still_refuses_a_dirty_worktree_with_one_probe() {
        let (_dir, manager) = repo_with_commit();
        let path = manager.worktree_path_for("ws", "dirty").expect("path");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws", "dirty", &path))
            .expect("create worktree");
        fs::write(path.join("untracked.txt"), "dirty\n").expect("write dirty file");

        let (result, status_calls) = count_status_calls(|| manager.safe_delete(&path));
        assert!(matches!(result, Err(WorktreeError::DirtyWorktree { .. })));
        assert_eq!(status_calls, 1, "the refusal must cost one status probe");
        assert!(path.exists(), "a refused delete leaves the checkout in place");
    }

    #[test]
    fn join_git_relative_path_and_symlinked_repo_root_resolve_cleanly() {
        assert_eq!(
            join_git_relative_path(Path::new("/repo/.git/worktrees/lane-a"), "../.."),
            PathBuf::from("/repo/.git")
        );
        #[cfg(windows)]
        assert_eq!(
            join_git_relative_path(Path::new(r"\\?\C:\repo\.git\worktrees\lane-a"), "../.."),
            PathBuf::from(r"C:\repo\.git")
        );

        #[cfg(unix)]
        {
            let temp = TempDir::new().expect("temp dir");
            let real_dir = temp.path().join("real-workspace");
            let link_dir = temp.path().join("symlink-workspace");
            fs::create_dir_all(&real_dir).expect("create real workspace");
            std::os::unix::fs::symlink(&real_dir, &link_dir).expect("create symlink");
            let manager = WorktreeManager::new(&link_dir);
            let resolved = manager
                .resolve_registered_worktree_path(&link_dir)
                .expect("symlinked repo_root must resolve");
            assert_eq!(resolved, fs::canonicalize(&real_dir).unwrap());
        }
    }
}
