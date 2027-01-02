//! Automatic turn-boundary checkpoint capture for managed Git worktrees.
//!
//! When an agent starts a turn inside a local managed worktree (`.ferryx-worktrees/<ws>/<slug>`
//! or legacy `.orca-worktrees/...`), the daemon captures a deduplicated, GC-safe `turn:`
//! checkpoint off the async runtime via [`ferryx_foundation::blocking::run_blocking`] unless
//! `ferryx.worktree.autoTurnCheckpoints` is configured to `false`.

use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::ssh_prefix::is_remote;
use ferryx_foundation::worktree_naming::{
    configured_auto_turn_checkpoints, settings_path, split_repo_root,
};
use ferryx_worktree::checkpoint::{create_auto_turn_checkpoint, WorktreeCheckpoint};
use ferryx_worktree::{git::run_git, WorktreeError};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

static WORKTREE_CAPTURE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_for_worktree(root: &Path) -> Arc<Mutex<()>> {
    let mut guard = WORKTREE_CAPTURE_LOCKS.lock();
    Arc::clone(
        guard
            .entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Returns true when an incoming agent-state report marks a turn boundary that should trigger an
/// automatic turn checkpoint.
///
/// Explicit `turnStarted` hooks (such as `UserPromptSubmit`) always count, and an `idle`/absent ->
/// `working` transition covers agents that report state directly through an extension without
/// hook events. Mid-turn `working` -> `blocked` -> `working` or repeated `PreToolUse`/`PostToolUse`
/// reports do not re-trigger capture.
pub fn should_capture_turn_checkpoint(
    previous_state: Option<&str>,
    new_state: &str,
    turn_started_flag: bool,
) -> bool {
    turn_started_flag || (new_state == "working" && matches!(previous_state, None | Some("idle")))
}

fn format_turn_label(agent: Option<&str>) -> String {
    match agent.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("turn:{name}"),
        None => "turn:agent".to_string(),
    }
}

fn resolve_managed_checkout(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let canonical_cwd = std::fs::canonicalize(cwd).ok()?;
    let top_raw = run_git(&canonical_cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    let wt_root = std::fs::canonicalize(top_raw.trim()).ok()?;
    let wt_str = wt_root.to_string_lossy();
    let repo_root_str = split_repo_root(&wt_str)?;
    let repo_root = std::fs::canonicalize(repo_root_str).ok()?;
    Some((repo_root, wt_root))
}

/// Synchronous core of automatic turn-boundary capture. Must only be invoked inside
/// [`run_blocking`].
pub fn capture_managed_turn_checkpoint_sync(
    cwd: &Path,
    agent: Option<&str>,
    settings_override: Option<&Path>,
    now_ms: u64,
) -> Result<Option<WorktreeCheckpoint>, WorktreeError> {
    let Some((repo_root, wt_root)) = resolve_managed_checkout(cwd) else {
        return Ok(None);
    };
    let default_settings = if settings_override.is_none() {
        settings_path()
    } else {
        None
    };
    let effective_settings = settings_override.or(default_settings.as_deref());
    if !configured_auto_turn_checkpoints(effective_settings, &repo_root) {
        return Ok(None);
    }

    let lock = lock_for_worktree(&wt_root);
    let _capture_guard = lock.lock();
    let label = format_turn_label(agent);
    create_auto_turn_checkpoint(&wt_root, &label, now_ms)
}

/// Captures an automatic turn-boundary checkpoint for a local managed worktree, strictly
/// executing all filesystem and git work via [`run_blocking`].
pub async fn maybe_capture_managed_turn_checkpoint(
    cwd: PathBuf,
    workspace_id: String,
    has_managed_worktree: bool,
    agent: Option<String>,
    settings_override: Option<PathBuf>,
    now_ms: u64,
) -> Result<Option<WorktreeCheckpoint>, IpcError> {
    if is_remote(&workspace_id) || workspace_id.starts_with("daemon:") {
        return Ok(None);
    }
    if !has_managed_worktree && split_repo_root(&cwd.to_string_lossy()).is_none() {
        return Ok(None);
    }
    run_blocking(move || {
        capture_managed_turn_checkpoint_sync(
            &cwd,
            agent.as_deref(),
            settings_override.as_deref(),
            now_ms,
        )
        .map_err(IpcError::from)
    })
    .await
}
