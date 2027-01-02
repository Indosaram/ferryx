//! Desktop Tauri commands for worktree custody; pure checkpoint and retired-worktree
//! logic lives in [`ferryx_worktree::worktree_custody`].

#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError};
#[cfg(feature = "desktop")]
use crate::worktree::checkpoint::{RestoreCheckpointResult, WorktreeCheckpoint};
#[cfg(feature = "desktop")]
use crate::worktree::{RetirementPurgePreview, WorkspaceRegistry};
#[cfg(feature = "desktop")]
use ferryx_worktree::worktree_custody::unix_now_ms;
pub use ferryx_worktree::worktree_custody::{
    worktree_checkpoint_create, worktree_checkpoint_delete, worktree_checkpoint_list,
    worktree_checkpoint_restore, worktree_preview_purge_retired, worktree_purge_retired,
    worktree_restore_retired, RetiredWorktreeRequest, WorktreeCheckpointCreateRequest,
    WorktreeCheckpointListRequest, WorktreeCheckpointRefRequest,
};
#[cfg(feature = "desktop")]
use tauri::State;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_checkpoint_create(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeCheckpointCreateRequest,
) -> Result<WorktreeCheckpoint, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_checkpoint_create(&registry, &request, unix_now_ms()?)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_checkpoint_list(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeCheckpointListRequest,
) -> Result<Vec<WorktreeCheckpoint>, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_checkpoint_list(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_checkpoint_restore(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeCheckpointRefRequest,
) -> Result<RestoreCheckpointResult, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_checkpoint_restore(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_checkpoint_delete(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeCheckpointRefRequest,
) -> Result<(), IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_checkpoint_delete(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_restore_retired(
    registry: State<'_, WorkspaceRegistry>,
    request: RetiredWorktreeRequest,
) -> Result<(), IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_restore_retired(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_preview_purge_retired(
    registry: State<'_, WorkspaceRegistry>,
    request: RetiredWorktreeRequest,
) -> Result<RetirementPurgePreview, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_preview_purge_retired(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_purge_retired(
    registry: State<'_, WorkspaceRegistry>,
    request: RetiredWorktreeRequest,
) -> Result<(), IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_purge_retired(&registry, &request)).await
}
