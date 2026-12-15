//! Worktree custody commands: anchored checkpoints (`worktree::checkpoint`) and the retired
//! worktree lifecycle (`WorktreeManager::{restore_retired_worktree, preview_purge_retired,
//! purge_retired_worktree}`).
//!
//! Every request addresses a checkout by workspace id plus [`WorktreeIdentity`], never by a raw
//! path, so the registry's root jail decides which directory is touched. The synchronous helpers
//! run git and disk I/O and are always called through `crate::ipc::run_blocking`; the `cmd_*` Tauri
//! commands are registered in the invoke handler separately.

#[cfg(feature = "desktop")]
use crate::ipc::run_blocking;
use crate::ipc::IpcError;
use crate::worktree::checkpoint::{self, WorktreeCheckpoint};
use crate::worktree::{
    RetirementPurgePreview, WorkspaceRegistry, Worktree, WorktreeError, WorktreeIdentity,
    WorktreeManager,
};
use serde::{Deserialize, Serialize};
#[cfg(feature = "desktop")]
use tauri::State;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCheckpointCreateRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCheckpointListRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCheckpointRefRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub ref_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetiredWorktreeRequest {
    pub workspace_id: String,
    pub receipt_id: String,
}

fn local_manager(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
) -> Result<WorktreeManager, IpcError> {
    if crate::ssh::projects::is_remote(workspace_id) || workspace_id.starts_with("daemon:") {
        return Err(WorktreeError::RemoteUnsupported.into());
    }
    registry.manager(workspace_id).map_err(IpcError::from)
}

fn resolve_local(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    identity: &WorktreeIdentity,
) -> Result<(WorktreeManager, Worktree), IpcError> {
    local_manager(registry, workspace_id)?;
    registry
        .resolve_worktree(workspace_id, identity)
        .map_err(IpcError::from)
}

#[cfg(feature = "desktop")]
fn unix_now_ms() -> Result<u64, IpcError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .map_err(|error| IpcError::internal(format!("system clock is before 1970: {error}")))
}

pub fn worktree_checkpoint_create(
    registry: &WorkspaceRegistry,
    request: &WorktreeCheckpointCreateRequest,
    now_ms: u64,
) -> Result<WorktreeCheckpoint, IpcError> {
    let (_, worktree) = resolve_local(registry, &request.workspace_id, &request.worktree)?;
    checkpoint::create_checkpoint(
        &worktree.path,
        request.label.as_deref().unwrap_or_default(),
        now_ms,
    )
    .map_err(IpcError::from)
}

pub fn worktree_checkpoint_list(
    registry: &WorkspaceRegistry,
    request: &WorktreeCheckpointListRequest,
) -> Result<Vec<WorktreeCheckpoint>, IpcError> {
    let (manager, worktree) = resolve_local(registry, &request.workspace_id, &request.worktree)?;
    checkpoint::list_checkpoints(manager.repo_root(), Some(&worktree.path)).map_err(IpcError::from)
}

pub fn worktree_checkpoint_restore(
    registry: &WorkspaceRegistry,
    request: &WorktreeCheckpointRefRequest,
) -> Result<WorktreeCheckpoint, IpcError> {
    let (_, worktree) = resolve_local(registry, &request.workspace_id, &request.worktree)?;
    checkpoint::restore_checkpoint(&worktree.path, &request.ref_name).map_err(IpcError::from)
}

/// Deletes a checkpoint only when it belongs to the addressed worktree.
pub fn worktree_checkpoint_delete(
    registry: &WorkspaceRegistry,
    request: &WorktreeCheckpointRefRequest,
) -> Result<(), IpcError> {
    checkpoint::validate_checkpoint_ref(&request.ref_name)?;
    let (manager, worktree) = resolve_local(registry, &request.workspace_id, &request.worktree)?;
    let owned = checkpoint::list_checkpoints(manager.repo_root(), Some(&worktree.path))?
        .iter()
        .any(|checkpoint| checkpoint.ref_name == request.ref_name);
    if !owned {
        return Err(WorktreeError::InvalidNamespace {
            reason: format!(
                "checkpoint '{}' does not belong to this worktree",
                request.ref_name
            ),
        }
        .into());
    }
    checkpoint::delete_checkpoint(manager.repo_root(), &request.ref_name).map_err(IpcError::from)
}

pub fn worktree_restore_retired(
    registry: &WorkspaceRegistry,
    request: &RetiredWorktreeRequest,
) -> Result<(), IpcError> {
    local_manager(registry, &request.workspace_id)?
        .restore_retired_worktree(&request.receipt_id)
        .map_err(IpcError::from)
}

pub fn worktree_preview_purge_retired(
    registry: &WorkspaceRegistry,
    request: &RetiredWorktreeRequest,
) -> Result<RetirementPurgePreview, IpcError> {
    local_manager(registry, &request.workspace_id)?
        .preview_purge_retired(&request.receipt_id)
        .map_err(IpcError::from)
}

/// Irreversible: the UI must have the owner's explicit confirmation before calling this.
pub fn worktree_purge_retired(
    registry: &WorkspaceRegistry,
    request: &RetiredWorktreeRequest,
) -> Result<(), IpcError> {
    local_manager(registry, &request.workspace_id)?
        .purge_retired_worktree(&request.receipt_id)
        .map_err(IpcError::from)
}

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
) -> Result<WorktreeCheckpoint, IpcError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::IpcErrorCode;
    use crate::worktree::tests::setup_test_repo;
    use crate::worktree::CreateWorktreeOptions;

    fn registered() -> (tempfile::TempDir, WorkspaceRegistry, WorktreeIdentity) {
        let (temp, manager) = setup_test_repo();
        let path = manager.worktree_path_for("ws-ipc", "task").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-ipc", "task", &path))
            .unwrap();
        let registry = WorkspaceRegistry::new();
        registry
            .register("workspace-ipc", manager.repo_root())
            .unwrap();
        let identity = WorktreeIdentity {
            ws_id: "ws-ipc".into(),
            slug: "task".into(),
        };
        (temp, registry, identity)
    }

    #[test]
    fn checkpoint_wrappers_round_trip_through_the_identity_root_jail() {
        let (_temp, registry, identity) = registered();
        let (_, worktree) = registry
            .resolve_worktree("workspace-ipc", &identity)
            .unwrap();
        std::fs::write(worktree.path.join("note.txt"), "v1\n").unwrap();
        let created = worktree_checkpoint_create(
            &registry,
            &WorktreeCheckpointCreateRequest {
                workspace_id: "workspace-ipc".into(),
                worktree: identity.clone(),
                label: Some("ipc".into()),
            },
            42,
        )
        .unwrap();
        let listed = worktree_checkpoint_list(
            &registry,
            &WorktreeCheckpointListRequest {
                workspace_id: "workspace-ipc".into(),
                worktree: identity.clone(),
            },
        )
        .unwrap();
        assert_eq!(listed, vec![created.clone()]);

        std::fs::write(worktree.path.join("note.txt"), "v2\n").unwrap();
        let by_ref = WorktreeCheckpointRefRequest {
            workspace_id: "workspace-ipc".into(),
            worktree: identity.clone(),
            ref_name: created.ref_name.clone(),
        };
        worktree_checkpoint_restore(&registry, &by_ref).unwrap();
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("note.txt")).unwrap(),
            "v1\n"
        );
        worktree_checkpoint_delete(&registry, &by_ref).unwrap();
        let refused = worktree_checkpoint_delete(
            &registry,
            &WorktreeCheckpointRefRequest {
                ref_name: "refs/heads/main".into(),
                ..by_ref
            },
        )
        .unwrap_err();
        assert_eq!(refused.code, IpcErrorCode::InvalidNamespace);
    }

    #[test]
    fn remote_and_unknown_workspaces_are_refused() {
        let (_temp, registry, identity) = registered();
        let remote_id = format!("{}x", crate::ssh::projects::REMOTE_PREFIX);
        for workspace_id in [remote_id.as_str(), "daemon:host", "missing"] {
            let request = WorktreeCheckpointListRequest {
                workspace_id: workspace_id.into(),
                worktree: identity.clone(),
            };
            assert!(worktree_checkpoint_list(&registry, &request).is_err());
        }
        let request = WorktreeCheckpointListRequest {
            workspace_id: "workspace-ipc".into(),
            worktree: WorktreeIdentity {
                ws_id: "ws-ipc".into(),
                slug: "other".into(),
            },
        };
        assert!(worktree_checkpoint_list(&registry, &request).is_err());
    }
}
