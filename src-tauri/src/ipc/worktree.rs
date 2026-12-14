use crate::daemon::{
    protocol::{DaemonRequest, DaemonResponse},
    DaemonClient,
};
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use crate::remote::companion_state::CompanionStateStore;
use crate::remote::machine_protocol::GitWriteReceipt;
#[cfg(feature = "desktop")]
use crate::remote::machine_protocol::GitWriteStatus;
#[cfg(feature = "desktop")]
use crate::worktree::changes::{
    git_changes_status, git_commit, git_diff, git_push, git_stage, git_unstage, GitPushOutcome,
    GitPushResult,
};
use crate::worktree::changes::{
    git_commit_with_receipt, git_push_with_receipt, CommitOptions, GitChangeError, GitDiffScope,
    GitWriteLedger, PushOptions,
};
use crate::worktree::{
    BranchDeletionPreview, DirtyState, ExternalWorktree, WorkspaceRegistry, Worktree,
    WorktreeIdentity,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

pub const WORKTREE_CHANGED_EVENT: &str = "worktree_changed";

#[cfg(feature = "desktop")]
static DIRTY_SNAPSHOTS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, bool>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

#[cfg(feature = "desktop")]
fn record_dirty_snapshot(canonical: std::path::PathBuf, is_dirty: bool) -> bool {
    let previous = DIRTY_SNAPSHOTS.lock().insert(canonical, is_dirty);
    matches!(previous, Some(previous_dirty) if previous_dirty != is_dirty)
}

#[cfg(feature = "desktop")]
fn clear_dirty_snapshot(path: &std::path::Path) {
    DIRTY_SNAPSHOTS.lock().remove(path);
}

pub(crate) fn worktree_response(response: DaemonResponse) -> Result<DaemonResponse, IpcError> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorktreeChangeKind {
    Created,
    Deleted,
    DestructivelyDeleted,
    #[serde(rename = "dirtyChanged")]
    DirtyChanged,
    Pruned,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeChangedPayload {
    pub workspace_id: String,
    /// `None` for a checkout addressed by path (the main checkout or an unmanaged worktree).
    pub worktree: Option<WorktreeIdentity>,
    pub kind: WorktreeChangeKind,
}

#[cfg(feature = "desktop")]
pub(crate) fn emit_worktree_changed<R: Runtime>(
    app: &AppHandle<R>,
    workspace_id: String,
    worktree: WorktreeIdentity,
    kind: WorktreeChangeKind,
) -> Result<(), IpcError> {
    emit_change_payload(app, workspace_id, Some(worktree), kind)
}

#[cfg(feature = "desktop")]
fn emit_change_payload<R: Runtime>(
    app: &AppHandle<R>,
    workspace_id: String,
    worktree: Option<WorktreeIdentity>,
    kind: WorktreeChangeKind,
) -> Result<(), IpcError> {
    app.emit(
        WORKTREE_CHANGED_EVENT,
        WorktreeChangedPayload {
            workspace_id,
            worktree,
            kind,
        },
    )
    .map_err(|error| IpcError::internal(format!("failed to emit worktree_changed: {error}")))
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_list<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<Vec<Worktree>, IpcError> {
    if crate::ssh::projects::is_remote(&workspace_id) {
        let store = crate::ipc::ssh::get_ssh_store_path(&app)?;
        let id = workspace_id.clone();
        let (project, host) =
            run_blocking(move || crate::ssh::projects::resolve(&store, &id)).await?;
        let environment = crate::ssh::runtime::detect_for(&host, project.platform).await?;
        let remote_worktrees =
            crate::ssh::worktree::list_remote(&host, &environment, &project.repo_root)
                .await
                .inspect_err(|err| {
                    if err.code == IpcErrorCode::IoError {
                        crate::ssh::runtime::invalidate(&host);
                    }
                })?;
        let worktrees = remote_worktrees
            .into_iter()
            .map(|wt| Worktree {
                path: std::path::PathBuf::from(wt.path),
                head: wt.head.unwrap_or_default(),
                branch: wt.branch,
                bare: wt.bare,
                detached: wt.detached,
                locked: None,
                prunable: None,
            })
            .collect();
        return Ok(worktrees);
    }
    if workspace_id.starts_with("daemon:") {
        return Ok(Vec::new());
    }

    let registry = (*registry).clone();
    run_blocking(move || {
        let manager = registry.manager(&workspace_id).map_err(IpcError::from)?;
        if !manager.is_git_backed() {
            return Ok(Vec::new());
        }
        manager.list_worktrees().map_err(IpcError::from)
    })
    .await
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
}

fn worktree_settings_for(
    workspace_id: &str,
    manager: &crate::worktree::WorktreeManager,
) -> WorktreeSettingsResponse {
    let layout = manager.layout();
    WorktreeSettingsResponse {
        workspace_id: workspace_id.to_string(),
        branch_prefix: layout.branch_prefix,
        worktree_dir: layout.worktree_dir.to_string(),
        configured_prefix: crate::worktree::naming::configured_prefix(
            manager.settings_path(),
            manager.repo_root(),
        ),
        setup_command: crate::worktree::naming::configured_setup_command(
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
        crate::worktree::naming::validate_branch_prefix(prefix).map_err(|error| {
            IpcError::from(crate::worktree::WorktreeError::InvalidNamespace {
                reason: error.reason,
            })
        })?;
    }
    if let Some(command) = request.setup_command.as_deref() {
        crate::worktree::naming::validate_setup_command(command).map_err(|error| {
            IpcError::from(crate::worktree::WorktreeError::InvalidSetupCommand {
                reason: error.reason,
            })
        })?;
    }
    let path = manager.settings_path().ok_or_else(|| {
        IpcError::internal(
            "No Ferryx data directory; set FERRYX_DATA_DIR to store worktree settings",
        )
    })?;
    crate::worktree::naming::write_repo_settings(
        path,
        manager.repo_root(),
        request.branch_prefix.as_deref(),
        request.setup_command.as_deref(),
    )
    .map_err(|error| IpcError::from(crate::worktree::WorktreeError::Io(error)))?;
    Ok(worktree_settings_for(&request.workspace_id, &manager))
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_settings_get(
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<WorktreeSettingsResponse, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_settings_get(&registry, &workspace_id)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_settings_set(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeSettingsSetRequest,
) -> Result<WorktreeSettingsResponse, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_settings_set(&registry, &request)).await
}

#[cfg(feature = "desktop")]
/// Lists the registered local repository's worktrees that Git knows about but that live outside
/// the project folder (for example Orca's). The UI asks before importing any of them; remote and
/// paired projects have no local Git state to inspect and report none.
#[tauri::command]
pub async fn cmd_worktree_list_external(
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<Vec<ExternalWorktree>, IpcError> {
    if crate::ssh::projects::is_remote(&workspace_id) || workspace_id.starts_with("daemon:") {
        return Ok(Vec::new());
    }
    let registry = (*registry).clone();
    run_blocking(move || {
        let manager = registry.manager(&workspace_id).map_err(IpcError::from)?;
        manager.list_external_worktrees().map_err(IpcError::from)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_create<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: CreateWorktreeRequest,
) -> Result<Worktree, IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    WorkspaceRegistry::validate_workspace_id(&workspace_id).map_err(IpcError::from)?;
    let created = match worktree_response(
        app.state::<Arc<DaemonClient>>()
            .send_request(DaemonRequest::CreateWorktree {
                workspace_id,
                worktree: identity,
                base_ref: request.base_ref,
            })
            .await?,
    )? {
        DaemonResponse::CreateWorktreeOk { worktree } => worktree,
        _ => return Err(IpcError::internal("Unexpected worktree response")),
    };
    registry.bump_revision();

    emit_worktree_changed(
        &app,
        event_workspace_id,
        event_identity,
        WorktreeChangeKind::Created,
    )?;
    Ok(created)
}

#[cfg(feature = "desktop")]
async fn delete_worktree<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
    destructive: bool,
) -> Result<(), IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let delete_branch = request.delete_branch.unwrap_or(false);
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    WorkspaceRegistry::validate_workspace_id(&workspace_id).map_err(IpcError::from)?;
    // Capture both the raw managed path and its canonical form before the daemon removes the
    // checkout/record, since `DIRTY_SNAPSHOTS` keys on the canonical path when the checkout exists.
    // Resolution stats every managed dir and reads worktree settings, so both run on the blocking
    // pool: no synchronous filesystem or settings I/O on an async thread.
    let (deleted_path, canonical_deleted_path) = {
        let registry = registry.clone();
        let workspace_id = workspace_id.clone();
        let identity = identity.clone();
        run_blocking(move || {
            let deleted_path = registry
                .manager(&workspace_id)
                .map_err(IpcError::from)?
                .worktree_path_for(&identity.ws_id, &identity.slug)
                .map_err(IpcError::from)?;
            let canonical_deleted_path = std::fs::canonicalize(&deleted_path).ok();
            Ok((deleted_path, canonical_deleted_path))
        })
        .await?
    };
    let pruned = match worktree_response(
        app.state::<Arc<DaemonClient>>()
            .send_request(DaemonRequest::DeleteWorktree {
                workspace_id,
                worktree: identity,
                delete_branch,
                destructive,
            })
            .await?,
    )? {
        DaemonResponse::DeleteWorktreeOk { pruned } => pruned,
        _ => return Err(IpcError::internal("Unexpected worktree response")),
    };
    registry.bump_revision();
    clear_dirty_snapshot(&deleted_path);
    if let Some(ref canonical_path) = canonical_deleted_path {
        clear_dirty_snapshot(canonical_path);
    }

    // The disk-scan cache is optional app state: a host that never managed it
    // (a test harness, or a future embedder) must still be able to delete a
    // worktree. `state()` panics when unmanaged, so ask for it fallibly the way
    // every other optional-state call site in this crate does.
    if let Some(scans) = app.try_state::<crate::ipc::worktree_disk::WorktreeDiskScans>() {
        if let Some(snapshot) = scans.remove_deleted(&event_workspace_id, &deleted_path) {
            let _ = app.emit(
                crate::ipc::worktree_disk::WORKTREE_DISK_SCAN_PROGRESS_EVENT,
                snapshot,
            );
        }
    }

    emit_worktree_changed(
        &app,
        event_workspace_id.clone(),
        event_identity.clone(),
        if destructive {
            WorktreeChangeKind::DestructivelyDeleted
        } else {
            WorktreeChangeKind::Deleted
        },
    )?;
    if pruned {
        emit_worktree_changed(
            &app,
            event_workspace_id,
            event_identity,
            WorktreeChangeKind::Pruned,
        )?;
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
) -> Result<(), IpcError> {
    delete_worktree(app, registry, request, false).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete_destructive<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
) -> Result<(), IpcError> {
    delete_worktree(app, registry, request, true).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete_preview(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeStatusRequest,
) -> Result<BranchDeletionPreview, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let (manager, worktree) = registry
            .resolve_deletion_worktree(&request.workspace_id, &request.worktree)
            .map_err(IpcError::from)?;
        manager
            .branch_deletion_preview(&worktree.path)
            .map_err(IpcError::from)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_status<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeStatusRequest,
) -> Result<DirtyState, IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    let (status, changed) = run_blocking(move || {
        let (manager, worktree) = registry
            .resolve_worktree(&workspace_id, &identity)
            .map_err(IpcError::from)?;
        let canonical = manager
            .canonical_allowed_path(&worktree.path)
            .map_err(IpcError::from)?;
        let status = crate::worktree::git_status_porcelain(&canonical).map_err(IpcError::from)?;
        let changed = record_dirty_snapshot(canonical, status.is_dirty);
        Ok((status, changed))
    })
    .await?;

    if changed {
        emit_worktree_changed(
            &app,
            event_workspace_id,
            event_identity,
            WorktreeChangeKind::DirtyChanged,
        )?;
    }
    Ok(status)
}

/// Status for the Changes panel: resolves the target once, runs `git_changes_status` once,
/// and for managed worktrees derives `is_dirty` to update dirty tracking and emit `DirtyChanged`
/// when toggled.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_changes_status<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreePushRequest,
) -> Result<DirtyState, IpcError> {
    let WorktreePushRequest {
        workspace_id,
        worktree,
        worktree_path,
        ..
    } = request;
    let event_workspace_id = workspace_id.clone();
    let event_identity = worktree.clone();
    let registry = (*registry).clone();

    let (status, changed) = run_blocking(move || {
        let (canonical, track_dirty) = match (worktree, worktree_path) {
            (Some(identity), None) => {
                let (manager, resolved) = registry
                    .resolve_worktree(&workspace_id, &identity)
                    .map_err(IpcError::from)?;
                let canonical = manager
                    .canonical_allowed_path(&resolved.path)
                    .map_err(IpcError::from)?;
                (canonical, true)
            }
            (None, Some(path)) => (
                registry
                    .resolve_checkout_path(&workspace_id, &path)
                    .map_err(IpcError::from)?,
                false,
            ),
            _ => {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "Pass exactly one of worktree or worktreePath",
                ))
            }
        };
        let status = git_changes_status(&canonical).map_err(IpcError::from)?;
        let changed = if track_dirty {
            record_dirty_snapshot(canonical, status.is_dirty)
        } else {
            false
        };
        Ok((status, changed))
    })
    .await?;

    if changed {
        if let Some(identity) = event_identity {
            emit_worktree_changed(
                &app,
                event_workspace_id,
                identity,
                WorktreeChangeKind::DirtyChanged,
            )?;
        }
    }
    Ok(status)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeDiffRequest {
    pub workspace_id: String,
    /// A managed worktree. When absent, `worktree_path` addresses the checkout instead.
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_path: Option<std::path::PathBuf>,
    pub scope: GitDiffScope,
    pub file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreePathsRequest {
    pub workspace_id: String,
    /// A managed worktree. When absent, `worktree_path` addresses the checkout instead.
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_path: Option<std::path::PathBuf>,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCommitRequest {
    pub workspace_id: String,
    /// A managed worktree. When absent, `worktree_path` addresses the checkout instead.
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_path: Option<std::path::PathBuf>,
    pub message: String,
    /// Makes the commit idempotent: a retry with the same id replays the stored receipt.
    #[serde(default)]
    pub request_id: Option<String>,
    /// When set, the commit is refused (`GIT_HEAD_MOVED`) unless HEAD is exactly this sha.
    #[serde(default)]
    pub expected_head: Option<String>,
    /// When set, the commit is refused (`GIT_BRANCH_MOVED`) unless this branch is checked out.
    #[serde(default)]
    pub expected_branch: Option<String>,
    /// Opt-in: stamp the `Ferryx-Attribution` trailer of this backend session.
    #[serde(default)]
    pub attribute_session_id: Option<String>,
}

/// Status or push target: a managed worktree, or any checkout inside the project root by path.
/// The write fence (`request_id`, `expected_head`, `expected_branch`) applies to push only;
/// `attribute_session_id` is accepted for the shared TypeScript fence type and has no effect on a
/// push.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreePushRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_path: Option<std::path::PathBuf>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub expected_head: Option<String>,
    #[serde(default)]
    pub expected_branch: Option<String>,
    #[serde(default)]
    pub attribute_session_id: Option<String>,
}

/// A remote commit (todo 39): the fence is required, and the target is only ever a workspace id
/// and a worktree slug, never a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RemoteCommitRequest {
    pub request_id: String,
    pub expected_head: String,
    pub expected_branch: String,
    pub message: String,
    #[serde(default)]
    pub attribute_session_id: Option<String>,
}

/// A remote push (todo 39): the fence is required; never forces.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RemotePushRequest {
    pub request_id: String,
    pub expected_head: String,
    pub expected_branch: String,
    #[serde(default)]
    pub remote: Option<String>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The companion state file beside the rest of this machine's Ferryx data.
#[cfg(feature = "desktop")]
fn open_companion_store() -> Result<CompanionStateStore, GitChangeError> {
    let data = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .ok_or_else(|| GitChangeError::ReceiptStore("no Ferryx data directory".into()))?;
    CompanionStateStore::open(crate::attribution::companion_state_path(&data))
        .map_err(|error| GitChangeError::ReceiptStore(error.to_string()))
}

/// The opaque checkout id a receipt is fenced to: workspace and slug, or a digest of the
/// requested path, so no filesystem path is ever stored in a receipt.
fn write_target_id(
    workspace_id: &str,
    identity: Option<&WorktreeIdentity>,
    path: Option<&std::path::Path>,
) -> String {
    use sha2::{Digest, Sha256};
    match (identity, path) {
        (Some(identity), _) => format!("{workspace_id}/{}/{}", identity.ws_id, identity.slug),
        (None, Some(path)) => {
            let digest = Sha256::digest(path.to_string_lossy().as_bytes());
            let hex: String = digest
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{workspace_id}/path-{hex}")
        }
        (None, None) => workspace_id.to_string(),
    }
}

/// The opt-in attribution trailers of `session_id`: its opaque token, and no model label (the
/// companion record carries none, so none is published).
fn attribution_trailers(
    store: &CompanionStateStore,
    session_id: &str,
    now_ms: u64,
) -> Result<(String, Option<String>), GitChangeError> {
    if session_id.trim().is_empty() {
        return Err(GitChangeError::InvalidAttribution);
    }
    store
        .update(now_ms, |state| {
            Ok(crate::attribution::attribution_token_for(
                state, session_id, now_ms,
            ))
        })
        .map(|token| (token, None))
        .map_err(|error| GitChangeError::ReceiptStore(error.to_string()))
}

/// Runs a git write under a 40 s budget. The grant sender lives for the whole write, so a closed
/// channel can never read as a revocation.
fn with_write_budget<T>(work: impl FnOnce() -> T) -> T {
    let (_grant, revoked) = tokio::sync::watch::channel(false);
    crate::worktree::git::with_git_budget(
        crate::worktree::git::GitBudget {
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(40),
            revoked,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancellation: None,
        },
        work,
    )
}

/// Resolves `<workspace_id>/<slug>` the way the remote API addresses worktrees (the worktree's
/// `ws_id` is the workspace id) to its jailed canonical path.
fn remote_worktree_path(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    slug: &str,
) -> Result<std::path::PathBuf, IpcError> {
    let identity = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: slug.to_string(),
    };
    let (manager, worktree) = registry
        .resolve_worktree(workspace_id, &identity)
        .map_err(IpcError::from)?;
    manager
        .canonical_allowed_path(&worktree.path)
        .map_err(IpcError::from)
}

/// Remote commit with a durable receipt (mounted by todo 39). Never takes a path.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn commit_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    workspace_id: String,
    slug: String,
    request: RemoteCommitRequest,
) -> Result<GitWriteReceipt, IpcError> {
    run_blocking(move || {
        let path = remote_worktree_path(&registry, &workspace_id, &slug)?;
        let now = now_ms();
        let attribution = request
            .attribute_session_id
            .as_deref()
            .map(|session| attribution_trailers(&store, session, now))
            .transpose()?;
        let options = CommitOptions {
            message: request.message,
            request_id: Some(request.request_id),
            expected_head: Some(request.expected_head),
            expected_branch: Some(request.expected_branch),
            attribution_trailers: attribution,
        };
        let ledger = GitWriteLedger {
            store: &store,
            repo_id: write_target_id(
                &workspace_id,
                Some(&WorktreeIdentity {
                    ws_id: workspace_id.clone(),
                    slug: slug.clone(),
                }),
                None,
            ),
            now_ms: now,
        };
        with_write_budget(|| git_commit_with_receipt(&path, &options, &ledger))
            .map_err(IpcError::from)
    })
    .await
}

/// Remote push with a durable receipt (mounted by todo 39). Never takes a path; never forces.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn push_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    workspace_id: String,
    slug: String,
    request: RemotePushRequest,
) -> Result<GitWriteReceipt, IpcError> {
    run_blocking(move || {
        let path = remote_worktree_path(&registry, &workspace_id, &slug)?;
        let options = PushOptions {
            request_id: Some(request.request_id),
            expected_head: Some(request.expected_head),
            expected_branch: Some(request.expected_branch),
            remote: request.remote,
        };
        let ledger = GitWriteLedger {
            store: &store,
            repo_id: write_target_id(
                &workspace_id,
                Some(&WorktreeIdentity {
                    ws_id: workspace_id.clone(),
                    slug: slug.clone(),
                }),
                None,
            ),
            now_ms: now_ms(),
        };
        with_write_budget(|| git_push_with_receipt(&path, &options, &ledger))
            .map(|outcome| outcome.receipt)
            .map_err(IpcError::from)
    })
    .await
}

impl From<GitChangeError> for IpcError {
    fn from(error: GitChangeError) -> Self {
        let message = error.to_string();
        match error {
            GitChangeError::NothingToCommit => Self::new(IpcErrorCode::GitNothingToCommit, message),
            GitChangeError::PushRejected { stderr } => {
                Self::new(IpcErrorCode::GitPushRejected, message)
                    .with_details(serde_json::json!({ "stderr": stderr }))
            }
            GitChangeError::NoRemote => Self::new(IpcErrorCode::GitNoRemote, message),
            GitChangeError::EmptyMessage => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "empty_message" })),
            GitChangeError::DetachedHead => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "detached_head" })),
            GitChangeError::InvalidCommit { sha } => {
                Self::new(IpcErrorCode::InvalidArgument, message)
                    .with_details(serde_json::json!({ "reason": "invalid_commit", "sha": sha }))
            }
            GitChangeError::InvalidRevision { value } => {
                Self::new(IpcErrorCode::InvalidArgument, message).with_details(
                    serde_json::json!({ "reason": "invalid_revision", "value": value }),
                )
            }
            GitChangeError::HeadMoved { expected, actual } => {
                Self::new(IpcErrorCode::Custom(GIT_HEAD_MOVED.into()), message)
                    .with_details(serde_json::json!({ "expected": expected, "actual": actual }))
            }
            GitChangeError::BranchMoved { expected, actual } => {
                Self::new(IpcErrorCode::Custom(GIT_BRANCH_MOVED.into()), message)
                    .with_details(serde_json::json!({ "expected": expected, "actual": actual }))
            }
            GitChangeError::InvalidAttribution => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "invalid_attribution" })),
            GitChangeError::InvalidRequestId => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "invalid_request_id" })),
            GitChangeError::RequestConflict { request_id } => {
                Self::new(IpcErrorCode::RequestConflict, message)
                    .with_details(serde_json::json!({ "requestId": request_id }))
            }
            GitChangeError::OutcomeUnknown { request_id } => {
                Self::new(IpcErrorCode::OperationOutcomeUnknown, message)
                    .with_details(serde_json::json!({ "requestId": request_id }))
            }
            GitChangeError::ReceiptStore(_) => Self::new(IpcErrorCode::InternalError, message),
            GitChangeError::Worktree(error) => error.into(),
        }
    }
}

/// Wire code of a git write refused because HEAD is not the expected sha.
pub const GIT_HEAD_MOVED: &str = "GIT_HEAD_MOVED";
/// Wire code of a git write refused because the expected branch is not checked out.
pub const GIT_BRANCH_MOVED: &str = "GIT_BRANCH_MOVED";

/// Emits worktree_changed after a Git operation that already succeeded. A failed emit only
/// delays the UI refresh, so it is logged and never turned into an error for the caller.
#[cfg(feature = "desktop")]
fn notify_worktree_changed<R: Runtime>(
    app: &AppHandle<R>,
    workspace_id: String,
    worktree: Option<WorktreeIdentity>,
    kind: WorktreeChangeKind,
) {
    // Callers run this only after the jailed resolve and the Git operation succeeded, so a
    // path outside the project root never reaches it. Path targets carry no identity.
    if let Err(error) = emit_change_payload(app, workspace_id, worktree, kind) {
        tracing::warn!(
            ?error,
            ?kind,
            "worktree_changed emit failed after a successful git operation"
        );
    }
}

/// Resolves a managed worktree to its jailed canonical path and runs `work` there on a
/// blocking thread.
#[cfg(feature = "desktop")]
async fn with_worktree_path<T: Send + 'static>(
    registry: WorkspaceRegistry,
    workspace_id: String,
    identity: Option<WorktreeIdentity>,
    worktree_path: Option<std::path::PathBuf>,
    work: impl FnOnce(&std::path::Path) -> Result<T, GitChangeError> + Send + 'static,
) -> Result<T, IpcError> {
    run_blocking(move || {
        let path = match (identity, worktree_path) {
            (Some(identity), None) => {
                let (manager, worktree) = registry
                    .resolve_worktree(&workspace_id, &identity)
                    .map_err(IpcError::from)?;
                manager
                    .canonical_allowed_path(&worktree.path)
                    .map_err(IpcError::from)?
            }
            (None, Some(path)) => registry
                .resolve_checkout_path(&workspace_id, &path)
                .map_err(IpcError::from)?,
            _ => {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "Pass exactly one of worktree or worktreePath",
                ))
            }
        };
        work(&path).map_err(IpcError::from)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_diff(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeDiffRequest,
) -> Result<String, IpcError> {
    let WorktreeDiffRequest {
        workspace_id,
        worktree,
        worktree_path,
        scope,
        file,
    } = request;
    with_worktree_path(
        (*registry).clone(),
        workspace_id,
        worktree,
        worktree_path,
        move |path| git_diff(path, &scope, file.as_deref()),
    )
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_stage<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreePathsRequest,
) -> Result<(), IpcError> {
    let WorktreePathsRequest {
        workspace_id,
        worktree,
        worktree_path,
        paths,
    } = request;
    let event = (workspace_id.clone(), worktree.clone());
    with_worktree_path(
        (*registry).clone(),
        workspace_id,
        worktree,
        worktree_path,
        move |path| git_stage(path, &paths),
    )
    .await?;
    notify_worktree_changed(&app, event.0, event.1, WorktreeChangeKind::DirtyChanged);
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_unstage<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreePathsRequest,
) -> Result<(), IpcError> {
    let WorktreePathsRequest {
        workspace_id,
        worktree,
        worktree_path,
        paths,
    } = request;
    let event = (workspace_id.clone(), worktree.clone());
    with_worktree_path(
        (*registry).clone(),
        workspace_id,
        worktree,
        worktree_path,
        move |path| git_unstage(path, &paths),
    )
    .await?;
    notify_worktree_changed(&app, event.0, event.1, WorktreeChangeKind::DirtyChanged);
    Ok(())
}

/// Commits the staged changes and returns the new commit sha. With `requestId` the commit is
/// idempotent (a retry replays the receipt); a supplied `expectedHead`/`expectedBranch` is
/// enforced before anything is written.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_commit<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeCommitRequest,
) -> Result<String, IpcError> {
    let WorktreeCommitRequest {
        workspace_id,
        worktree,
        worktree_path,
        message,
        request_id,
        expected_head,
        expected_branch,
        attribute_session_id,
    } = request;
    let event = (workspace_id.clone(), worktree.clone());
    let repo_id = write_target_id(&workspace_id, worktree.as_ref(), worktree_path.as_deref());
    let sha = with_worktree_path(
        (*registry).clone(),
        workspace_id,
        worktree,
        worktree_path,
        move |path| {
            let now = now_ms();
            let store = if request_id.is_some() || attribute_session_id.is_some() {
                Some(open_companion_store()?)
            } else {
                None
            };
            let attribution = match (attribute_session_id.as_deref(), store.as_ref()) {
                (Some(session), Some(store)) => Some(attribution_trailers(store, session, now)?),
                _ => None,
            };
            let options = CommitOptions {
                message,
                request_id,
                expected_head,
                expected_branch,
                attribution_trailers: attribution,
            };
            with_write_budget(|| match (&options.request_id, store.as_ref()) {
                (Some(request_id), Some(store)) => {
                    let ledger = GitWriteLedger {
                        store,
                        repo_id,
                        now_ms: now,
                    };
                    let receipt = git_commit_with_receipt(path, &options, &ledger)?;
                    receipt
                        .resulting_head
                        .ok_or_else(|| GitChangeError::OutcomeUnknown {
                            request_id: request_id.clone(),
                        })
                }
                _ => git_commit(path, &options),
            })
        },
    )
    .await?;
    notify_worktree_changed(&app, event.0, event.1, WorktreeChangeKind::Updated);
    Ok(sha)
}

/// Pushes the worktree branch to its upstream (or `origin` with `-u`). Never forces. With
/// `requestId` the push is idempotent; a replayed rejection is `GIT_PUSH_REJECTED` again.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_push<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreePushRequest,
) -> Result<GitPushResult, IpcError> {
    let WorktreePushRequest {
        workspace_id,
        worktree,
        worktree_path,
        request_id,
        expected_head,
        expected_branch,
        attribute_session_id: _,
    } = request;
    let event = (workspace_id.clone(), worktree.clone());
    let repo_id = write_target_id(&workspace_id, worktree.as_ref(), worktree_path.as_deref());
    let result = with_worktree_path(
        (*registry).clone(),
        workspace_id,
        worktree,
        worktree_path,
        move |path| {
            let options = PushOptions {
                request_id,
                expected_head,
                expected_branch,
                remote: None,
            };
            if options.request_id.is_none() {
                return with_write_budget(|| git_push(path, &options));
            }
            let store = open_companion_store()?;
            let ledger = GitWriteLedger {
                store: &store,
                repo_id,
                now_ms: now_ms(),
            };
            let outcome = with_write_budget(|| git_push_with_receipt(path, &options, &ledger))?;
            push_result_from_receipt(outcome)
        },
    )
    .await?;
    notify_worktree_changed(&app, event.0, event.1, WorktreeChangeKind::Updated);
    Ok(result)
}

/// The desktop shape of a receipted push. A replayed rejection is a rejection again, and an
/// unknown outcome is never reported as a success.
#[cfg(feature = "desktop")]
fn push_result_from_receipt(outcome: GitPushOutcome) -> Result<GitPushResult, GitChangeError> {
    let GitPushOutcome {
        receipt,
        set_upstream,
    } = outcome;
    match receipt.status {
        GitWriteStatus::Applied => Ok(GitPushResult {
            remote: receipt
                .remote_ref
                .as_deref()
                .and_then(|remote_ref| remote_ref.split_once(':'))
                .map(|(remote, _)| remote.to_string())
                .unwrap_or_default(),
            branch: receipt.branch,
            set_upstream,
        }),
        GitWriteStatus::Rejected => Err(GitChangeError::PushRejected {
            stderr: "the remote rejected this push when it first ran".into(),
        }),
        GitWriteStatus::Unknown => Err(GitChangeError::OutcomeUnknown {
            request_id: receipt.request_id,
        }),
    }
}

/// The turn sources the Changes panel shows when no daemon answered with any: one terminal
/// source that says no turn edge was recorded, never an empty list.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
fn turn_sources_or_unavailable(
    answer: Option<Vec<crate::worktree::turn_snapshots::TurnDiffSourceDto>>,
) -> Vec<crate::worktree::turn_snapshots::TurnDiffSourceDto> {
    use crate::worktree::turn_snapshots::{
        TurnDiffAvailability, TurnDiffSourceDto, TERMINAL_TURN_SOURCE_LABEL,
    };
    match answer {
        Some(sources) if !sources.is_empty() => sources,
        _ => vec![TurnDiffSourceDto::new(
            TERMINAL_TURN_SOURCE_LABEL,
            TurnDiffAvailability::no_boundary_signal(),
        )],
    }
}

/// The terminal turn-diff sources the daemon recorded for the checkout at `worktree_path`
/// (optionally one session), shaped as `TurnDiffSource[]` in `ChangesPanel.tsx`. The path is
/// canonicalized on the blocking pool so it matches the daemon's pane working directories.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) async fn worktree_turn_sources(
    daemon: &DaemonClient,
    worktree_path: String,
    session_id: Option<String>,
) -> Result<Vec<crate::worktree::turn_snapshots::TurnDiffSourceDto>, String> {
    if worktree_path.trim().is_empty() {
        return Err("worktreePath is required".into());
    }
    let canonical = run_blocking(move || {
        std::fs::canonicalize(&worktree_path).map_err(|error| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("worktreePath is not readable: {error}"),
            )
        })
    })
    .await
    .map_err(|error| error.message)?;
    let session_id = session_id.filter(|id| !id.trim().is_empty());
    daemon
        .turn_sources(canonical.to_string_lossy().into_owned(), session_id)
        .await
        .map(turn_sources_or_unavailable)
        .map_err(|error| error.message)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_turn_sources(
    daemon: State<'_, Arc<DaemonClient>>,
    worktree_path: String,
    session_id: Option<String>,
) -> Result<Vec<crate::worktree::turn_snapshots::TurnDiffSourceDto>, String> {
    worktree_turn_sources(&daemon, worktree_path, session_id).await
}

#[cfg(test)]
mod turn_sources_tests {
    use super::*;
    use crate::worktree::turn_snapshots::{TurnDiffAvailability, TurnDiffSourceDto, TurnSnapshot};

    #[test]
    fn a_daemon_without_turn_sources_reads_as_one_unavailable_terminal_source() {
        let unavailable = serde_json::json!([
            { "label": "Terminal", "availability": { "state": "unavailable", "reason": "NO_TURN_BOUNDARY_SIGNAL" } }
        ]);
        assert_eq!(
            serde_json::to_value(turn_sources_or_unavailable(None)).unwrap(),
            unavailable
        );
        assert_eq!(
            serde_json::to_value(turn_sources_or_unavailable(Some(Vec::new()))).unwrap(),
            unavailable
        );
        let recorded = vec![TurnDiffSourceDto::new(
            "Terminal",
            TurnDiffAvailability::Available {
                turns: vec![TurnSnapshot {
                    turn_id: "pty-turn-1".into(),
                    before_tree_oid: "a".repeat(40),
                    after_tree_oid: None,
                    captured_at_ms: 1,
                }],
            },
        )];
        assert_eq!(
            turn_sources_or_unavailable(Some(recorded.clone())),
            recorded
        );
    }

    #[test]
    fn the_turn_sources_request_names_its_fields_in_camel_case() {
        let request = DaemonRequest::TurnSources {
            worktree_path: "/repo/wt".into(),
            session_id: Some("pty-1".into()),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({ "type": "turnSources", "worktreePath": "/repo/wt", "sessionId": "pty-1" })
        );
    }
}

#[cfg(test)]
mod git_change_error_tests {
    use super::*;

    #[test]
    fn git_change_errors_map_to_structured_codes() {
        let code =
            |error: GitChangeError| serde_json::to_value(IpcError::from(error).code).unwrap();
        assert_eq!(
            code(GitChangeError::NothingToCommit),
            "GIT_NOTHING_TO_COMMIT"
        );
        assert_eq!(code(GitChangeError::NoRemote), "GIT_NO_REMOTE");
        let rejected = IpcError::from(GitChangeError::PushRejected {
            stderr: "! [rejected]".into(),
        });
        assert_eq!(
            serde_json::to_value(&rejected.code).unwrap(),
            "GIT_PUSH_REJECTED"
        );
        assert_eq!(rejected.details.unwrap()["stderr"], "! [rejected]");
        assert_eq!(code(GitChangeError::EmptyMessage), "INVALID_ARGUMENT");
        let outside = GitChangeError::Worktree(crate::worktree::WorktreeError::InvalidPath {
            path: "../x".into(),
            reason: "parent traversal".into(),
        });
        assert_eq!(code(outside), "INVALID_PATH");
        for wire in [
            "GIT_NOTHING_TO_COMMIT",
            "GIT_PUSH_REJECTED",
            "GIT_NO_REMOTE",
        ] {
            assert_eq!(
                serde_json::to_value(IpcErrorCode::from_code_str(wire)).unwrap(),
                wire
            );
        }
    }

    #[test]
    fn diff_scope_wire_shape() {
        let scope: GitDiffScope =
            serde_json::from_value(serde_json::json!({ "kind": "commit", "sha": "abc1234" }))
                .unwrap();
        assert_eq!(
            scope,
            GitDiffScope::Commit {
                sha: "abc1234".into()
            }
        );
        let staged: GitDiffScope =
            serde_json::from_value(serde_json::json!({ "kind": "staged" })).unwrap();
        assert_eq!(staged, GitDiffScope::Staged);
        let working: GitDiffScope =
            serde_json::from_value(serde_json::json!({ "kind": "workingTree" })).unwrap();
        assert_eq!(working, GitDiffScope::WorkingTree);
        let branch: GitDiffScope =
            serde_json::from_value(serde_json::json!({ "kind": "branch", "base": "main" }))
                .unwrap();
        assert_eq!(
            branch,
            GitDiffScope::Branch {
                base: "main".into()
            }
        );
        let tree: GitDiffScope = serde_json::from_value(
            serde_json::json!({ "kind": "tree", "from": "a".repeat(40), "to": "b".repeat(40) }),
        )
        .unwrap();
        assert_eq!(
            tree,
            GitDiffScope::Tree {
                from: "a".repeat(40),
                to: Some("b".repeat(40))
            }
        );
    }

    #[test]
    fn git_write_fence_errors_map_to_structured_codes() {
        let code =
            |error: GitChangeError| serde_json::to_value(IpcError::from(error).code).unwrap();
        let moved = IpcError::from(GitChangeError::HeadMoved {
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(serde_json::to_value(&moved.code).unwrap(), "GIT_HEAD_MOVED");
        assert_eq!(moved.details.unwrap()["actual"], "b");
        assert_eq!(
            code(GitChangeError::BranchMoved {
                expected: "main".into(),
                actual: "other".into()
            }),
            "GIT_BRANCH_MOVED"
        );
        assert_eq!(
            code(GitChangeError::RequestConflict {
                request_id: "r".into()
            }),
            "REQUEST_CONFLICT"
        );
        assert_eq!(
            code(GitChangeError::OutcomeUnknown {
                request_id: "r".into()
            }),
            "OPERATION_OUTCOME_UNKNOWN"
        );
        assert_eq!(
            code(GitChangeError::InvalidRevision {
                value: "--exec=x".into()
            }),
            "INVALID_ARGUMENT"
        );
        assert_eq!(code(GitChangeError::InvalidRequestId), "INVALID_ARGUMENT");
        assert_eq!(code(GitChangeError::InvalidAttribution), "INVALID_ARGUMENT");
    }

    #[test]
    fn write_fence_fields_are_optional_on_desktop_and_required_on_remote() {
        let commit: WorktreeCommitRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "ws", "worktreePath": "/repo", "message": "m",
        }))
        .unwrap();
        assert_eq!(
            (
                commit.request_id,
                commit.expected_head,
                commit.expected_branch
            ),
            (None, None, None)
        );
        let fenced: WorktreeCommitRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "ws", "worktreePath": "/repo", "message": "m", "requestId": "r",
            "expectedHead": "h", "expectedBranch": "main", "attributeSessionId": "s",
        }))
        .unwrap();
        assert_eq!(fenced.attribute_session_id.as_deref(), Some("s"));
        let push: WorktreePushRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "ws", "worktreePath": "/repo", "requestId": "r", "expectedHead": "h",
        }))
        .unwrap();
        assert_eq!(push.request_id.as_deref(), Some("r"));
        assert!(serde_json::from_value::<WorktreePushRequest>(
            serde_json::json!({ "workspaceId": "ws", "force": true })
        )
        .is_err());
        assert!(serde_json::from_value::<RemoteCommitRequest>(
            serde_json::json!({ "requestId": "r", "message": "m", "expectedBranch": "main" })
        )
        .is_err());
        assert!(serde_json::from_value::<RemotePushRequest>(
            serde_json::json!({ "requestId": "r", "expectedHead": "h", "expectedBranch": "b", "worktreePath": "/x" })
        )
        .is_err());
    }

    #[test]
    fn write_target_ids_never_carry_a_path() {
        let identity = WorktreeIdentity {
            ws_id: "ws".into(),
            slug: "feat".into(),
        };
        assert_eq!(write_target_id("ws", Some(&identity), None), "ws/ws/feat");
        let by_path = write_target_id(
            "ws",
            None,
            Some(std::path::Path::new("/home/me/secret repo")),
        );
        assert!(
            by_path.starts_with("ws/path-") && !by_path.contains("secret"),
            "{by_path}"
        );
    }
}

#[cfg(test)]
mod remote_git_write_tests {
    use super::*;
    use crate::worktree::{run_git, CreateWorktreeOptions};

    struct Fixture {
        dir: tempfile::TempDir,
        registry: WorkspaceRegistry,
        store: Arc<CompanionStateStore>,
        worktree: std::path::PathBuf,
        branch: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.name", "Remote write fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        run_git(&repo, &["add", "a.txt"]).unwrap();
        run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        )
        .unwrap();
        let bare = dir.path().join("remote.git");
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("ws1", &repo).unwrap();
        let manager = registry.manager("ws1").unwrap();
        let path = manager.worktree_path_for("ws1", "feat").unwrap();
        let worktree = manager
            .create_worktree(CreateWorktreeOptions::new("ws1", "feat", &path))
            .unwrap()
            .path;
        let branch = run_git(&worktree, &["symbolic-ref", "--short", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let store = Arc::new(
            CompanionStateStore::open(dir.path().join("state").join("team-machine-state.v1.json"))
                .unwrap(),
        );
        Fixture {
            dir,
            registry,
            store,
            worktree,
            branch,
        }
    }

    fn head(path: &std::path::Path) -> String {
        run_git(path, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn remote_commit_and_push_are_idempotent_by_request_id_and_fenced_by_head() {
        let fx = fixture();
        let base = head(&fx.worktree);
        std::fs::write(fx.worktree.join("a.txt"), "base\nremote\n").unwrap();
        run_git(&fx.worktree, &["add", "a.txt"]).unwrap();
        let commit = || RemoteCommitRequest {
            request_id: "remote-commit-1".into(),
            expected_head: base.clone(),
            expected_branch: fx.branch.clone(),
            message: "from the phone".into(),
            attribute_session_id: Some("backend-session-1".into()),
        };
        let run_commit = |request: RemoteCommitRequest| {
            commit_for_remote(
                fx.registry.clone(),
                Arc::clone(&fx.store),
                "ws1".into(),
                "feat".into(),
                request,
            )
        };
        let first = run_commit(commit()).await.unwrap();
        let second = run_commit(commit()).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first.status,
            crate::remote::machine_protocol::GitWriteStatus::Applied
        );
        assert_eq!(first.repo_id, "ws1/ws1/feat");
        assert_eq!(
            first.resulting_head.as_deref(),
            Some(head(&fx.worktree).as_str())
        );
        assert_eq!(
            run_git(&fx.worktree, &["rev-list", "--count", "HEAD"])
                .unwrap()
                .trim(),
            "2"
        );
        let body = run_git(&fx.worktree, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains("Ferryx-Attribution: "), "{body}");
        assert!(
            !body.contains("backend-session-1"),
            "the session id never reaches the commit: {body}"
        );

        // A stale head is refused before anything is written.
        std::fs::write(fx.worktree.join("b.txt"), "b\n").unwrap();
        run_git(&fx.worktree, &["add", "b.txt"]).unwrap();
        let stale = RemoteCommitRequest {
            request_id: "remote-commit-2".into(),
            ..commit()
        };
        let refused = run_commit(stale).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(&refused.code).unwrap(),
            "GIT_HEAD_MOVED"
        );
        assert_eq!(
            run_git(&fx.worktree, &["rev-list", "--count", "HEAD"])
                .unwrap()
                .trim(),
            "2"
        );

        let pushed_head = head(&fx.worktree);
        let push = || RemotePushRequest {
            request_id: "remote-push-1".into(),
            expected_head: pushed_head.clone(),
            expected_branch: fx.branch.clone(),
            remote: None,
        };
        let run_push = |request: RemotePushRequest| {
            push_for_remote(
                fx.registry.clone(),
                Arc::clone(&fx.store),
                "ws1".into(),
                "feat".into(),
                request,
            )
        };
        let pushed = run_push(push()).await.unwrap();
        assert_eq!(run_push(push()).await.unwrap(), pushed);
        let bare = fx.dir.path().join("remote.git");
        let remote_head = format!("refs/heads/{}", fx.branch);
        assert_eq!(
            run_git(&bare, &["rev-parse", remote_head.as_str()])
                .unwrap()
                .trim(),
            pushed_head
        );
        assert!(run_git(&bare, &["for-each-ref", "refs/notes"])
            .unwrap()
            .trim()
            .is_empty());

        // An unknown worktree slug is refused; a path never addresses a remote write.
        let missing = push_for_remote(
            fx.registry.clone(),
            Arc::clone(&fx.store),
            "ws1".into(),
            "nope".into(),
            RemotePushRequest {
                request_id: "remote-push-2".into(),
                ..push()
            },
        )
        .await;
        assert!(missing.is_err(), "{missing:?}");
    }
}

#[cfg(test)]
mod worktree_settings_tests {
    use super::*;

    fn registry() -> (tempfile::TempDir, WorkspaceRegistry) {
        let (temp, manager) = crate::worktree::tests::setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.publish("ws1".into(), manager);
        (temp, registry)
    }

    fn set(
        registry: &WorkspaceRegistry,
        prefix: Option<&str>,
        command: Option<&str>,
    ) -> Result<WorktreeSettingsResponse, IpcError> {
        worktree_settings_set(
            registry,
            &WorktreeSettingsSetRequest {
                workspace_id: "ws1".into(),
                branch_prefix: prefix.map(str::to_string),
                setup_command: command.map(str::to_string),
            },
        )
    }

    #[test]
    fn setup_command_round_trips_and_a_multi_line_one_is_refused_without_writing() {
        let (_temp, registry) = registry();
        let stored = set(&registry, Some("team"), Some("bun install")).unwrap();
        assert_eq!(stored.configured_prefix.as_deref(), Some("team"));
        assert_eq!(stored.setup_command.as_deref(), Some("bun install"));

        let refused = set(&registry, Some("other"), Some("bun install\nrm -rf x")).unwrap_err();
        assert_eq!(
            serde_json::to_value(&refused.code).unwrap(),
            "WORKTREE_SETUP_COMMAND_INVALID"
        );
        let unchanged = worktree_settings_get(&registry, "ws1").unwrap();
        assert_eq!(unchanged.configured_prefix.as_deref(), Some("team"));
        assert_eq!(unchanged.setup_command.as_deref(), Some("bun install"));

        let cleared = set(&registry, Some("team"), None).unwrap();
        assert_eq!(cleared.configured_prefix.as_deref(), Some("team"));
        assert_eq!(cleared.setup_command, None);
    }

    #[test]
    fn a_request_without_the_setup_command_field_still_parses() {
        let request: WorktreeSettingsSetRequest = serde_json::from_value(
            serde_json::json!({ "workspaceId": "ws1", "branchPrefix": null }),
        )
        .unwrap();
        assert_eq!(request.setup_command, None);
        assert_eq!(
            serde_json::to_value(IpcErrorCode::from_code_str(
                "WORKTREE_SETUP_COMMAND_INVALID"
            ))
            .unwrap(),
            "WORKTREE_SETUP_COMMAND_INVALID"
        );
    }
}

#[cfg(all(test, unix, feature = "desktop"))]
mod deletion_repair_tests {
    use super::*;
    use crate::ipc::worktree_disk::WorktreeDiskScans;
    use crate::worktree::{run_git, CreateWorktreeOptions};
    use tauri::{Listener, Manager};

    // Copy existing objects; never create commits or mutate the source repository.
    fn fixture() -> (
        tempfile::TempDir,
        WorkspaceRegistry,
        WorktreeIdentity,
        Worktree,
    ) {
        let target_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let dir = std::env::var("TMPDIR")
            .ok()
            .and_then(|t| tempfile::tempdir_in(t).ok())
            .or_else(|| tempfile::tempdir_in(&target_dir).ok())
            .unwrap_or_else(|| tempfile::tempdir().unwrap());
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]).unwrap();
        run_git(&repo, &["config", "user.name", "Deletion fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["commit", "--allow-empty", "-m", "base"]).unwrap();
        std::fs::write(repo.join("target.txt"), b"unmerged change").unwrap();
        run_git(&repo, &["add", "target.txt"]).unwrap();
        run_git(&repo, &["commit", "-m", "target"]).unwrap();
        let tip = run_git(&repo, &["rev-parse", "HEAD"]).unwrap();
        run_git(&repo, &["checkout", "--detach", "HEAD~1"]).unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("repair", &repo).unwrap();
        let manager = registry.manager("repair").unwrap();
        let identity = WorktreeIdentity {
            ws_id: "repair".into(),
            slug: "target".into(),
        };
        let path = manager
            .worktree_path_for(&identity.ws_id, &identity.slug)
            .unwrap();
        let wt = manager
            .create_worktree(
                CreateWorktreeOptions::new("repair", "target", path).with_base_ref(tip.trim()),
            )
            .unwrap();
        (dir, registry, identity, wt)
    }

    async fn deletion_daemon(
        root: &std::path::Path,
        registry: &WorkspaceRegistry,
    ) -> (
        Arc<DaemonClient>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let owner = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.join("config.json")),
            Some(root.join("auth.json")),
        ));
        owner
            .remote_state()
            .machine_services
            .as_ref()
            .unwrap()
            .workspaces
            .register(
                "repair",
                registry
                    .manager("repair")
                    .unwrap()
                    .repo_root()
                    .to_str()
                    .unwrap(),
            )
            .unwrap();
        let socket = root.join("repair.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        clients.spawn(owner.clone().handle_client(stream));
                    }
                }
            }
            clients.shutdown().await;
        });
        (Arc::new(DaemonClient::new_with_socket(socket)), stop, task)
    }

    async fn stop_deletion_daemon(
        stop: tokio::sync::oneshot::Sender<()>,
        mut task: tokio::task::JoinHandle<()>,
    ) {
        stop.send(()).unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(10), &mut task).await {
            Ok(result) => result.unwrap(),
            Err(_) => {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                panic!("deletion daemon failed to stop");
            }
        }
    }

    #[tokio::test]
    async fn deletion_repair_preview_reports_current_dirty_and_unmerged_loss() {
        let (_dir, registry, identity, wt) = fixture();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let request = WorktreeStatusRequest {
            workspace_id: "repair".into(),
            worktree: identity,
        };
        let clean = cmd_worktree_delete_preview(app.state(), request.clone())
            .await
            .unwrap();
        assert!(!clean.merged);
        let clean = serde_json::to_value(clean).unwrap();
        assert_eq!(
            clean["dirtyState"]["isDirty"], false,
            "preview must include current dirty state"
        );
        assert_eq!(clean["missing"], false);
        std::fs::write(wt.path.join("repair-untracked.txt"), b"current loss").unwrap();
        let dirty = serde_json::to_value(
            cmd_worktree_delete_preview(app.state(), request)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dirty["merged"], false);
        assert_eq!(dirty["dirtyState"]["isDirty"], true);
        assert_eq!(
            dirty["dirtyState"]["files"],
            serde_json::json!([{ "statusCode": "??", "path": "repair-untracked.txt" }])
        );
    }

    #[tokio::test]
    async fn deletion_repair_missing_record_preview_and_targeted_cleanup() {
        let (_dir, registry, identity, wt) = fixture();
        let manager = registry.manager("repair").unwrap();
        let other = manager.worktree_path_for("repair", "other").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("repair", "other", &other))
            .unwrap();
        let outside = manager.repo_root().parent().unwrap().join("outside");
        run_git(
            manager.repo_root(),
            &[
                "worktree",
                "add",
                "--detach",
                outside.to_str().unwrap(),
                "HEAD",
            ],
        )
        .unwrap();
        for path in [&wt.path, &other, &outside] {
            std::fs::remove_dir_all(path).unwrap();
        }
        let (client, stop, daemon) = deletion_daemon(_dir.path(), &registry).await;
        let app = tauri::test::mock_builder()
            .manage(client)
            .manage(registry)
            .manage(WorktreeDiskScans::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let preview = cmd_worktree_delete_preview(
            app.state(),
            WorktreeStatusRequest {
                workspace_id: "repair".into(),
                worktree: identity.clone(),
            },
        )
        .await;
        assert!(
            preview.is_ok(),
            "missing managed Git record must resolve for preview: {preview:?}"
        );
        assert_eq!(
            serde_json::to_value(preview.unwrap()).unwrap()["missing"],
            true
        );
        cmd_worktree_delete_destructive(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: "repair".into(),
                worktree: identity,
                delete_branch: Some(true),
            },
        )
        .await
        .unwrap();
        let records = crate::worktree::git_worktree_list(manager.repo_root()).unwrap();
        assert!(!records.iter().any(|r| r.path == wt.path));
        assert!(records.iter().any(|r| r.path == other));
        assert!(records.iter().any(|r| r.path == outside));
        assert!(manager.canonical_allowed_path(&outside).is_err());
        assert!(manager
            .find_worktree_by_slug("repair", "other")
            .unwrap()
            .is_none());
        stop_deletion_daemon(stop, daemon).await;
    }

    #[tokio::test]
    async fn deletion_repair_success_removes_cached_row_and_blocks_stale_worker() {
        let (_dir, registry, identity, wt) = fixture();
        let scans = WorktreeDiskScans::default();
        let row = crate::worktree::disk::WorktreeDiskRow {
            worktree: wt.clone(),
            size_bytes: Some(1),
            last_commit_at: None,
            is_dirty: Some(false),
            dirty_files: vec![],
            error: None,
        };
        let (initial, _) = scans.begin("repair", false);
        scans.finish("repair", &initial.scan_id, Ok(vec![row.clone()]));
        let (worker, _) = scans.begin("repair", true);
        let (client, stop, daemon) = deletion_daemon(_dir.path(), &registry).await;
        let app = tauri::test::mock_builder()
            .manage(client)
            .manage(registry)
            .manage(scans.clone())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (scan_event_tx, mut scan_event_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(
            crate::ipc::worktree_disk::WORKTREE_DISK_SCAN_PROGRESS_EVENT,
            move |event: tauri::Event| {
                let snapshot: crate::ipc::worktree_disk::DiskScanSnapshot =
                    serde_json::from_str(event.payload()).unwrap();
                scan_event_tx.send(snapshot).unwrap();
            },
        );
        cmd_worktree_delete_destructive(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: "repair".into(),
                worktree: identity,
                delete_branch: Some(true),
            },
        )
        .await
        .unwrap();
        let cancelled_event =
            tokio::time::timeout(std::time::Duration::from_secs(5), scan_event_rx.recv())
                .await
                .expect("delete must emit scan cancellation event")
                .expect("event received");
        assert_eq!(
            cancelled_event.status,
            crate::ipc::worktree_disk::DiskScanStatus::Cancelled
        );
        assert_eq!(cancelled_event.scan_id, worker.scan_id);
        assert!(!wt.path.exists());
        assert!(
            scans
                .finish("repair", &worker.scan_id, Ok(vec![row]))
                .is_none(),
            "pre-delete worker must not resurrect deleted row"
        );
        assert!(scans.result("repair").unwrap().rows.is_empty());
        let (cached, _) = scans.begin("repair", false);
        assert!(cached.rows.is_empty(), "reopen must not return deleted row");
        stop_deletion_daemon(stop, daemon).await;
    }
}

#[cfg(all(test, feature = "desktop"))]
mod change_event_tests {
    use super::*;
    use crate::worktree::{run_git, CreateWorktreeOptions};
    use tauri::Listener;

    #[tokio::test]
    async fn cmd_worktree_changes_status_preserves_paths_and_validates_targets() {
        let (dir, registry, identity, wt, outside, plain) = run_blocking(|| {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
            run_git(&repo, &["config", "user.name", "Changes status fixture"]).unwrap();
            run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
            run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
            std::fs::write(repo.join("old file.txt"), "base\n").unwrap();
            run_git(&repo, &["add", "old file.txt"]).unwrap();
            run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
            let registry = WorkspaceRegistry::new();
            registry.register("changes-status", &repo).unwrap();
            let manager = registry.manager("changes-status").unwrap();
            let identity = WorktreeIdentity {
                ws_id: "status".into(),
                slug: "files".into(),
            };
            let path = manager
                .worktree_path_for(&identity.ws_id, &identity.slug)
                .unwrap();
            let wt = manager
                .create_worktree(CreateWorktreeOptions::new(
                    &identity.ws_id,
                    &identity.slug,
                    &path,
                ))
                .unwrap();
            let outside = dir.path().join("outside");
            run_git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    outside.to_str().unwrap(),
                ],
            )
            .unwrap();
            let plain = repo.join("plain");
            std::fs::create_dir(&plain).unwrap();
            assert!(!manager.observe_dirty_state(&wt.path).unwrap().0.is_dirty);
            run_git(
                &wt.path,
                &[
                    "mv",
                    "old file.txt",
                    "\u{d55c}\u{ae00} \u{d30c}\u{c77c}.txt",
                ],
            )
            .unwrap();
            std::fs::create_dir(wt.path.join("dir")).unwrap();
            std::fs::write(wt.path.join("dir/new file.txt"), "new\n").unwrap();
            Ok((dir, registry, identity, wt, outside, plain))
        })
        .await
        .unwrap();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(WORKTREE_CHANGED_EVENT, move |event: tauri::Event| {
            tx.send(event.payload().to_string()).unwrap();
        });
        let managed = WorktreePushRequest {
            workspace_id: "changes-status".into(),
            worktree: Some(identity.clone()),
            worktree_path: None,
            ..Default::default()
        };
        let by_path = WorktreePushRequest {
            workspace_id: "changes-status".into(),
            worktree: None,
            worktree_path: Some(wt.path.clone()),
            ..Default::default()
        };
        for request in [managed.clone(), by_path.clone()] {
            let state = cmd_worktree_changes_status(app.handle().clone(), app.state(), request)
                .await
                .unwrap();
            assert!(state.is_dirty);
            assert_eq!(state.files.len(), 2);
            assert!(state.files.iter().any(|file| {
                file.path == "\u{d55c}\u{ae00} \u{d30c}\u{c77c}.txt" && file.status_code == "R "
            }));
            assert!(state
                .files
                .iter()
                .any(|file| { file.path == "dir/new file.txt" && file.status_code == "??" }));
        }
        let mut both = managed.clone();
        both.worktree_path = by_path.worktree_path.clone();
        let mut neither = by_path.clone();
        neither.worktree_path = None;
        for request in [both, neither] {
            let error = cmd_worktree_changes_status(app.handle().clone(), app.state(), request)
                .await
                .unwrap_err();
            assert_eq!(error.code, IpcErrorCode::InvalidArgument);
        }
        for path in [outside, plain] {
            let mut request = by_path.clone();
            request.worktree_path = Some(path);
            assert!(
                cmd_worktree_changes_status(app.handle().clone(), app.state(), request)
                    .await
                    .is_err()
            );
        }
        let mut missing_workspace = managed.clone();
        missing_workspace.workspace_id = "missing".into();
        let mut missing_identity = managed;
        missing_identity.worktree.as_mut().unwrap().slug = "missing".into();
        for request in [missing_workspace, missing_identity] {
            assert!(
                cmd_worktree_changes_status(app.handle().clone(), app.state(), request)
                    .await
                    .is_err()
            );
        }
        // The command is read-only: it must not run the sidebar's dirty observation first.
        assert!(
            rx.try_recv().is_err(),
            "Changes status must not emit sidebar dirty events"
        );
        drop(app);
        run_blocking(move || {
            dir.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stage_unstage_and_push_emit_worktree_changed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.name", "Event fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]).unwrap();
        run_git(dir.path(), &["init", "-q", "--bare", "remote.git"]).unwrap();
        let bare = dir.path().join("remote.git");
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("events", &repo).unwrap();
        let manager = registry.manager("events").unwrap();
        let identity = WorktreeIdentity {
            ws_id: "events".into(),
            slug: "wt".into(),
        };
        let path = manager.worktree_path_for("events", "wt").unwrap();
        let wt = manager
            .create_worktree(CreateWorktreeOptions::new("events", "wt", path))
            .unwrap();
        std::fs::write(wt.path.join("a.txt"), b"a").unwrap();

        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(WORKTREE_CHANGED_EVENT, move |event: tauri::Event| {
            let payload: WorktreeChangedPayload = serde_json::from_str(event.payload()).unwrap();
            tx.send(payload).unwrap();
        });
        let mut next = || {
            rx.try_recv()
                .expect("command must emit worktree_changed before returning")
        };
        let paths = WorktreePathsRequest {
            workspace_id: "events".into(),
            worktree: Some(identity.clone()),
            worktree_path: None,
            paths: vec!["a.txt".into()],
        };

        cmd_worktree_stage(app.handle().clone(), app.state(), paths.clone())
            .await
            .unwrap();
        let staged = next();
        assert_eq!(staged.kind, WorktreeChangeKind::DirtyChanged);
        assert_eq!(staged.workspace_id, "events");
        assert_eq!(staged.worktree, Some(identity.clone()));

        cmd_worktree_unstage(app.handle().clone(), app.state(), paths.clone())
            .await
            .unwrap();
        assert_eq!(next().kind, WorktreeChangeKind::DirtyChanged);

        cmd_worktree_stage(app.handle().clone(), app.state(), paths)
            .await
            .unwrap();
        next();
        cmd_worktree_commit(
            app.handle().clone(),
            app.state(),
            WorktreeCommitRequest {
                workspace_id: "events".into(),
                worktree: Some(identity.clone()),
                worktree_path: None,
                message: "a".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(next().kind, WorktreeChangeKind::Updated);

        cmd_worktree_push(
            app.handle().clone(),
            app.state(),
            WorktreePushRequest {
                workspace_id: "events".into(),
                worktree: Some(identity),
                worktree_path: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(next().kind, WorktreeChangeKind::Updated);
    }

    #[tokio::test]
    async fn the_main_checkout_is_addressed_by_path_inside_the_jail() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.name", "Path fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(repo.join("main.txt"), b"one\n").unwrap();
        run_git(&repo, &["add", "main.txt"]).unwrap();
        run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
        // A worktree Git records outside the project root stays out of reach.
        let outside = dir.path().join("outside");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                outside.to_str().unwrap(),
            ],
        )
        .unwrap();
        // An unmanaged worktree inside the root, not created through naming.rs, is reachable.
        let unmanaged = repo.join("hand-made");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                unmanaged.to_str().unwrap(),
            ],
        )
        .unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("paths", &repo).unwrap();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(WORKTREE_CHANGED_EVENT, move |event: tauri::Event| {
            let payload: WorktreeChangedPayload = serde_json::from_str(event.payload()).unwrap();
            tx.send(payload).unwrap();
        });

        std::fs::write(repo.join("main.txt"), b"one\ntwo\n").unwrap();
        let by_path = |path: &std::path::Path| WorktreePathsRequest {
            workspace_id: "paths".into(),
            worktree: None,
            worktree_path: Some(path.to_path_buf()),
            paths: vec!["main.txt".into()],
        };
        cmd_worktree_stage(app.handle().clone(), app.state(), by_path(&repo))
            .await
            .unwrap();
        let staged_event = rx
            .try_recv()
            .expect("a path-addressed stage emits worktree_changed");
        assert_eq!(staged_event.kind, WorktreeChangeKind::DirtyChanged);
        assert_eq!(staged_event.worktree, None);
        let staged = cmd_worktree_diff(
            app.state(),
            WorktreeDiffRequest {
                workspace_id: "paths".into(),
                worktree: None,
                worktree_path: Some(repo.clone()),
                scope: GitDiffScope::Staged,
                file: None,
            },
        )
        .await
        .unwrap();
        assert!(staged.contains("+two"), "{staged}");
        let sha = cmd_worktree_commit(
            app.handle().clone(),
            app.state(),
            WorktreeCommitRequest {
                workspace_id: "paths".into(),
                worktree: None,
                worktree_path: Some(repo.clone()),
                message: "main".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(run_git(&repo, &["rev-parse", "HEAD"]).unwrap().trim(), sha);
        let committed = rx
            .try_recv()
            .expect("a path-addressed commit emits worktree_changed");
        assert_eq!(committed.workspace_id, "paths");
        assert_eq!(committed.worktree, None);
        assert_eq!(committed.kind, WorktreeChangeKind::Updated);

        std::fs::write(unmanaged.join("main.txt"), b"changed\n").unwrap();
        cmd_worktree_stage(app.handle().clone(), app.state(), by_path(&unmanaged))
            .await
            .unwrap();
        assert!(!run_git(&unmanaged, &["diff", "--cached", "--name-only"])
            .unwrap()
            .is_empty());
        rx.try_recv()
            .expect("an unmanaged worktree stage emits worktree_changed");

        // Outside the jail, a directory that is not a checkout, and an escaping file path.
        let refused =
            cmd_worktree_stage(app.handle().clone(), app.state(), by_path(&outside)).await;
        assert!(refused.is_err(), "{refused:?}");
        std::fs::create_dir(repo.join("plain")).unwrap();
        let not_checkout = cmd_worktree_stage(
            app.handle().clone(),
            app.state(),
            by_path(&repo.join("plain")),
        )
        .await;
        assert!(not_checkout.is_err(), "{not_checkout:?}");
        let mut escape = by_path(&repo);
        escape.paths = vec!["../outside/x".into()];
        assert!(
            cmd_worktree_stage(app.handle().clone(), app.state(), escape)
                .await
                .is_err()
        );
        std::fs::write(repo.join("main.txt"), b"three\n").unwrap();
        let status = cmd_worktree_changes_status(
            app.handle().clone(),
            app.state(),
            WorktreePushRequest {
                workspace_id: "paths".into(),
                worktree: None,
                worktree_path: Some(repo.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            status.files.iter().any(|file| file.path == "main.txt"),
            "{status:?}"
        );
        let mut both = by_path(&repo);
        both.worktree = Some(WorktreeIdentity {
            ws_id: "paths".into(),
            slug: "x".into(),
        });
        assert!(cmd_worktree_stage(app.handle().clone(), app.state(), both)
            .await
            .is_err());
        // Nothing outside the jail, nor any refused request, emitted an event.
        assert!(
            rx.try_recv().is_err(),
            "refused targets must not emit worktree_changed"
        );
    }

    #[tokio::test]
    async fn changes_status_tracks_managed_dirty_toggles_in_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.name", "Status fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]).unwrap();

        let registry = WorkspaceRegistry::new();
        registry.register("status-ws", &repo).unwrap();
        let manager = registry.manager("status-ws").unwrap();
        let identity = WorktreeIdentity {
            ws_id: "status-ws".into(),
            slug: "wt".into(),
        };
        let path = manager.worktree_path_for("status-ws", "wt").unwrap();
        let wt = manager
            .create_worktree(CreateWorktreeOptions::new("status-ws", "wt", path))
            .unwrap();

        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(WORKTREE_CHANGED_EVENT, move |event: tauri::Event| {
            let payload: WorktreeChangedPayload = serde_json::from_str(event.payload()).unwrap();
            tx.send(payload).unwrap();
        });

        let req = || WorktreePushRequest {
            workspace_id: "status-ws".into(),
            worktree: Some(identity.clone()),
            worktree_path: None,
            ..Default::default()
        };

        // First observation establishes baseline (clean) without emitting.
        let clean = cmd_worktree_changes_status(app.handle().clone(), app.state(), req())
            .await
            .unwrap();
        assert!(!clean.is_dirty);
        assert!(rx.try_recv().is_err());

        // Creating an untracked file inside a nested dir flips clean -> dirty and expands `-uall`.
        std::fs::create_dir(wt.path.join("nested")).unwrap();
        std::fs::write(wt.path.join("nested/a.txt"), b"hello").unwrap();
        let dirty = cmd_worktree_changes_status(app.handle().clone(), app.state(), req())
            .await
            .unwrap();
        assert!(dirty.is_dirty);
        assert!(dirty.files.iter().any(|f| f.path == "nested/a.txt"));
        let toggled = rx
            .try_recv()
            .expect("clean -> dirty must emit DirtyChanged");
        assert_eq!(toggled.kind, WorktreeChangeKind::DirtyChanged);
        assert_eq!(toggled.worktree, Some(identity.clone()));

        // Steady dirty state must not re-emit.
        let still_dirty = cmd_worktree_changes_status(app.handle().clone(), app.state(), req())
            .await
            .unwrap();
        assert!(still_dirty.is_dirty);
        assert!(rx.try_recv().is_err());

        // Removing the file flips dirty -> clean and emits DirtyChanged again.
        std::fs::remove_dir_all(wt.path.join("nested")).unwrap();
        let clean_again = cmd_worktree_changes_status(app.handle().clone(), app.state(), req())
            .await
            .unwrap();
        assert!(!clean_again.is_dirty);
        let toggled_back = rx
            .try_recv()
            .expect("dirty -> clean must emit DirtyChanged");
        assert_eq!(toggled_back.kind, WorktreeChangeKind::DirtyChanged);
    }
}
