//! Pure worktree IPC DTOs, settings, external-config inspection, dirty-snapshot tracking,
//! and delete-preview logic (Tauri-free core of `ipc::worktree`).

use crate::hydrate::ExternalWorktreeConfigInspection;
use crate::{
    BranchDeletionPreview, DirtyState, ExternalWorktree, WorkspaceRegistry, Worktree,
    WorktreeError, WorktreeIdentity, WorktreeManager,
};
use ferryx_daemon_client::daemon::protocol::DaemonResponse;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::ssh_prefix::is_remote;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static DIRTY_SNAPSHOTS: LazyLock<Mutex<HashMap<PathBuf, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn record_dirty_snapshot(canonical: PathBuf, is_dirty: bool) -> bool {
    let previous = DIRTY_SNAPSHOTS.lock().insert(canonical, is_dirty);
    matches!(previous, Some(previous_dirty) if previous_dirty != is_dirty)
}

pub fn clear_dirty_snapshot(path: &Path) {
    DIRTY_SNAPSHOTS.lock().remove(path);
}

pub fn worktree_response(response: DaemonResponse) -> Result<DaemonResponse, IpcError> {
    match response {
        DaemonResponse::WorktreeError { error } => Err(error),
        DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
        response => Ok(response),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub delete_branch: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeStatusRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
}

/// Branch prefix and managed directory new worktrees of a repository use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSettingsResponse {
    pub workspace_id: String,
    /// The prefix new worktree branches get (`<prefix>/<ws>/<slug>`).
    pub branch_prefix: String,
    /// The directory, under the repository root, new worktrees are created in.
    pub worktree_dir: String,
    /// The prefix explicitly stored for this repository, if any.
    pub configured_prefix: Option<String>,
    /// The command typed into the first shell of every new worktree, if any.
    pub setup_command: Option<String>,
    /// Whether automatic per-turn checkpoints are enabled for managed worktrees (`ferryx.worktree.autoTurnCheckpoints`).
    #[serde(default = "default_auto_turn_checkpoints")]
    pub auto_turn_checkpoints: bool,
}

fn default_auto_turn_checkpoints() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeSettingsSetRequest {
    pub workspace_id: String,
    /// `None` clears the stored prefix and restores the default for the repository.
    pub branch_prefix: Option<String>,
    /// `None` clears the stored setup command.
    #[serde(default)]
    pub setup_command: Option<String>,
    /// Optional per-repository override for `ferryx.worktree.autoTurnCheckpoints`.
    /// When omitted (`None`), the existing setting is preserved.
    #[serde(default)]
    pub auto_turn_checkpoints: Option<bool>,
}

fn worktree_settings_for(
    workspace_id: &str,
    manager: &WorktreeManager,
) -> WorktreeSettingsResponse {
    let layout = manager.layout();
    WorktreeSettingsResponse {
        workspace_id: workspace_id.to_string(),
        branch_prefix: layout.branch_prefix,
        worktree_dir: layout.worktree_dir.to_string(),
        configured_prefix: crate::naming::configured_prefix(
            manager.settings_path(),
            manager.repo_root(),
        ),
        setup_command: crate::naming::configured_setup_command(
            manager.settings_path(),
            manager.repo_root(),
        ),
        auto_turn_checkpoints: crate::naming::configured_auto_turn_checkpoints(
            manager.settings_path(),
            manager.repo_root(),
        ),
    }
}

/// Reads the worktree naming of a local repository. The values live backend-side in
/// `<data>/worktree-settings.json`, so the daemon, SSH helper and CLI read the same setting.
pub fn worktree_settings_get(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
) -> Result<WorktreeSettingsResponse, IpcError> {
    WorkspaceRegistry::validate_workspace_id(workspace_id).map_err(IpcError::from)?;
    let manager = registry.manager(workspace_id).map_err(IpcError::from)?;
    Ok(worktree_settings_for(workspace_id, &manager))
}

/// Stores the branch prefix and setup command of a local repository after validating both.
/// An invalid prefix (`^[a-z0-9][a-z0-9._-]{0,30}$`) fails with `INVALID_NAMESPACE`; a setup
/// command that is empty, over 1024 bytes or not a single line fails with
/// `WORKTREE_SETUP_COMMAND_INVALID`. Nothing is stored when either is invalid.
pub fn worktree_settings_set(
    registry: &WorkspaceRegistry,
    request: &WorktreeSettingsSetRequest,
) -> Result<WorktreeSettingsResponse, IpcError> {
    WorkspaceRegistry::validate_workspace_id(&request.workspace_id).map_err(IpcError::from)?;
    let manager = registry
        .manager(&request.workspace_id)
        .map_err(IpcError::from)?;
    if let Some(prefix) = request.branch_prefix.as_deref() {
        crate::naming::validate_branch_prefix(prefix).map_err(|error| {
            IpcError::from(WorktreeError::InvalidNamespace {
                reason: error.reason,
            })
        })?;
    }
    if let Some(command) = request.setup_command.as_deref() {
        crate::naming::validate_setup_command(command).map_err(|error| {
            IpcError::from(WorktreeError::InvalidSetupCommand {
                reason: error.reason,
            })
        })?;
    }
    let path = manager.settings_path().ok_or_else(|| {
        IpcError::internal(
            "No Ferryx data directory; set FERRYX_DATA_DIR to store worktree settings",
        )
    })?;
    crate::naming::write_repo_settings_full(
        path,
        manager.repo_root(),
        request.branch_prefix.as_deref(),
        request.setup_command.as_deref(),
        request.auto_turn_checkpoints,
    )
    .map_err(|error| IpcError::from(WorktreeError::Io(error)))?;
    Ok(worktree_settings_for(&request.workspace_id, &manager))
}

/// Inspects `repo_path` for `.worktreeinclude` and external worktree configuration files
/// (`t3.json`, `conductor.json`, `.cursor/worktrees.json`), returning detected config files,
/// effective copy globs, override state, and unexecuted `setup_commands` for UI/CLI preview.
///
/// Setup commands are NEVER executed.
pub fn detect_external_worktree_configs(
    repo_path: &str,
) -> Result<ExternalWorktreeConfigInspection, IpcError> {
    let trimmed = repo_path.trim();
    if trimmed.is_empty() {
        return Err(IpcError::from(WorktreeError::InvalidRepoRoot {
            path: PathBuf::from(repo_path),
        }));
    }
    let path = Path::new(trimmed);
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        IpcError::from(WorktreeError::InvalidRepoRoot {
            path: path.to_path_buf(),
        })
    })?;
    if !canonical.is_dir() {
        return Err(IpcError::from(WorktreeError::InvalidRepoRoot {
            path: canonical,
        }));
    }
    crate::hydrate::inspect_external_worktree_configs(&canonical)
        .map_err(|error| IpcError::from(WorktreeError::from(error)))
}

/// Lists worktrees for a registered local workspace (returns empty for plain folders).
pub fn list_local_worktrees(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
) -> Result<Vec<Worktree>, IpcError> {
    let manager = registry.manager(workspace_id).map_err(IpcError::from)?;
    manager.list_worktrees().map_err(IpcError::from)
}

/// Lists external Git worktrees outside the registered local repository root.
pub fn list_external_worktrees(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
) -> Result<Vec<ExternalWorktree>, IpcError> {
    if is_remote(workspace_id) || workspace_id.starts_with("daemon:") {
        return Ok(Vec::new());
    }
    let manager = registry.manager(workspace_id).map_err(IpcError::from)?;
    manager.list_external_worktrees().map_err(IpcError::from)
}

/// Computes the branch/dirty deletion preview for a registered worktree identity.
pub fn delete_preview(
    registry: &WorkspaceRegistry,
    request: &WorktreeStatusRequest,
) -> Result<BranchDeletionPreview, IpcError> {
    let (manager, worktree) = registry
        .resolve_deletion_worktree(&request.workspace_id, &request.worktree)
        .map_err(IpcError::from)?;
    manager
        .branch_deletion_preview(&worktree.path)
        .map_err(IpcError::from)
}

/// Reads porcelain status for a worktree and updates the dirty-snapshot cache.
pub fn worktree_status_with_snapshot(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    identity: &WorktreeIdentity,
) -> Result<(DirtyState, bool), IpcError> {
    let (manager, worktree) = registry
        .resolve_worktree(workspace_id, identity)
        .map_err(IpcError::from)?;
    let canonical = manager
        .canonical_allowed_path(&worktree.path)
        .map_err(IpcError::from)?;
    let status = crate::git_status_porcelain(&canonical).map_err(IpcError::from)?;
    let changed = record_dirty_snapshot(canonical, status.is_dirty);
    Ok((status, changed))
}
