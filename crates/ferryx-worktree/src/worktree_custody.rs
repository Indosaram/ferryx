//! Worktree custody core: anchored checkpoints (`checkpoint`) and the retired
//! worktree lifecycle (`WorktreeManager::{restore_retired_worktree, preview_purge_retired,
//! purge_retired_worktree}`).
//!
//! Every request addresses a checkout by workspace id plus [`WorktreeIdentity`], never by a raw
//! path, so the registry's root jail decides which directory is touched.

use crate::checkpoint::{self, RestoreCheckpointResult, WorktreeCheckpoint, CHECKPOINT_REF_PREFIX};
use crate::git::run_git;
use crate::{
    RetirementPurgePreview, WorkspaceRegistry, Worktree, WorktreeError, WorktreeIdentity,
    WorktreeManager,
};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::ssh_prefix::is_remote;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    if is_remote(workspace_id) || workspace_id.starts_with("daemon:") {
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

pub fn unix_now_ms() -> Result<u64, IpcError> {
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
) -> Result<RestoreCheckpointResult, IpcError> {
    worktree_checkpoint_restore_at(registry, request, unix_now_ms()?)
}

pub fn worktree_checkpoint_restore_at(
    registry: &WorkspaceRegistry,
    request: &WorktreeCheckpointRefRequest,
    now_ms: u64,
) -> Result<RestoreCheckpointResult, IpcError> {
    let (_, worktree) = resolve_local(registry, &request.workspace_id, &request.worktree)?;
    checkpoint::restore_checkpoint_with_safety(&worktree.path, &request.ref_name, now_ms)
        .map_err(IpcError::from)
}

/// Normalizes either a full `refs/ferryx/checkpoints/<id>` ref or a bare `<id>` and validates it.
pub fn normalize_checkpoint_ref(ref_or_id: &str) -> Result<String, IpcError> {
    let trimmed = ref_or_id.trim();
    let candidate = if trimmed.contains('/') || trimmed.starts_with('-') {
        trimmed.to_string()
    } else {
        format!("{CHECKPOINT_REF_PREFIX}{trimmed}")
    };
    checkpoint::validate_checkpoint_ref(&candidate).map_err(IpcError::from)?;
    Ok(candidate)
}

/// Resolves `path` (which may be a checkout root or a subdirectory inside it) to the canonical
/// top-level git worktree root.
pub fn resolve_checkout_root(path: &Path) -> Result<PathBuf, IpcError> {
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        IpcError::from(WorktreeError::WorktreeNotFound {
            path: path.to_path_buf(),
        })
    })?;
    let top = run_git(&canonical, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        IpcError::from(WorktreeError::NotAGitRepository {
            path: path.to_path_buf(),
        })
    })?;
    std::fs::canonicalize(top.trim()).map_err(|_| {
        IpcError::from(WorktreeError::NotAGitRepository {
            path: path.to_path_buf(),
        })
    })
}

/// Path-addressed checkpoint creation for local CLI invocations (resolves subdirectories to their
/// checkout root).
pub fn worktree_checkpoint_create_at_path(
    path: &Path,
    label: Option<&str>,
    now_ms: u64,
) -> Result<WorktreeCheckpoint, IpcError> {
    let root = resolve_checkout_root(path)?;
    checkpoint::create_checkpoint(&root, label.unwrap_or_default(), now_ms).map_err(IpcError::from)
}

/// Path-addressed checkpoint listing scoped to the checkout containing `path`.
pub fn worktree_checkpoint_list_at_path(path: &Path) -> Result<Vec<WorktreeCheckpoint>, IpcError> {
    let root = resolve_checkout_root(path)?;
    checkpoint::list_checkpoints(&root, Some(&root)).map_err(IpcError::from)
}

/// Path-addressed checkpoint restore with automatic pre-restore safety snapshot.
pub fn worktree_checkpoint_restore_at_path(
    path: &Path,
    ref_or_id: &str,
    now_ms: u64,
) -> Result<RestoreCheckpointResult, IpcError> {
    let ref_name = normalize_checkpoint_ref(ref_or_id)?;
    let root = resolve_checkout_root(path)?;
    checkpoint::restore_checkpoint_with_safety(&root, &ref_name, now_ms).map_err(IpcError::from)
}

/// Path-addressed checkpoint deletion enforcing checkout ownership before removing the ref.
pub fn worktree_checkpoint_delete_at_path(
    path: &Path,
    ref_or_id: &str,
) -> Result<String, IpcError> {
    let ref_name = normalize_checkpoint_ref(ref_or_id)?;
    let root = resolve_checkout_root(path)?;
    let owned = checkpoint::list_checkpoints(&root, Some(&root))?
        .iter()
        .any(|checkpoint| checkpoint.ref_name == ref_name);
    if !owned {
        return Err(WorktreeError::InvalidNamespace {
            reason: format!("checkpoint '{ref_name}' does not belong to this worktree"),
        }
        .into());
    }
    checkpoint::delete_checkpoint(&root, &ref_name).map_err(IpcError::from)?;
    Ok(ref_name)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::setup_test_repo;
    use crate::CreateWorktreeOptions;
    use ferryx_foundation::ipc_error::IpcErrorCode;
    use ferryx_foundation::ssh_prefix::REMOTE_PREFIX;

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
        let restored = worktree_checkpoint_restore_at(&registry, &by_ref, 99).unwrap();
        assert_eq!(restored.restored.ref_name, created.ref_name);
        assert_eq!(
            restored.safety_checkpoint.label,
            format!("auto-pre-restore:{}", created.id)
        );
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("note.txt")).unwrap(),
            "v1\n"
        );
        // Restoring the safety ref brings back v2.
        let restore_safety = WorktreeCheckpointRefRequest {
            ref_name: restored.safety_checkpoint.ref_name.clone(),
            ..by_ref.clone()
        };
        worktree_checkpoint_restore_at(&registry, &restore_safety, 100).unwrap();
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("note.txt")).unwrap(),
            "v2\n"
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
    fn path_based_checkpoint_custody_supports_subdirectories_and_bare_ids() {
        let (_temp, registry, identity) = registered();
        let (_, worktree) = registry
            .resolve_worktree("workspace-ipc", &identity)
            .unwrap();
        let sub = worktree.path.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), "initial\n").unwrap();

        let created = worktree_checkpoint_create_at_path(&sub, Some("cli-snap"), 500).unwrap();
        assert_eq!(created.label, "cli-snap");
        let listed = worktree_checkpoint_list_at_path(&sub).unwrap();
        assert_eq!(listed, vec![created.clone()]);

        std::fs::write(sub.join("file.txt"), "modified\n").unwrap();
        let restored = worktree_checkpoint_restore_at_path(&sub, &created.id, 600).unwrap();
        assert_eq!(restored.restored.id, created.id);
        assert_eq!(
            restored.safety_checkpoint.label,
            format!("auto-pre-restore:{}", created.id)
        );
        assert_eq!(
            std::fs::read_to_string(sub.join("file.txt")).unwrap(),
            "initial\n"
        );

        let deleted_ref = worktree_checkpoint_delete_at_path(&sub, &created.id).unwrap();
        assert_eq!(deleted_ref, created.ref_name);
    }

    #[test]
    fn remote_and_unknown_workspaces_are_refused() {
        let (_temp, registry, identity) = registered();
        let remote_id = format!("{REMOTE_PREFIX}x");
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
