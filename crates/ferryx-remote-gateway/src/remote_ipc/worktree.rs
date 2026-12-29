//! Jailed worktree path resolution for the remote gateway.

use ferryx_foundation::ipc_error::IpcError;
use ferryx_worktree::{WorkspaceRegistry, WorktreeIdentity};

/// Resolves `<workspace_id>/<slug>` the way the remote API addresses worktrees (the worktree's
/// `ws_id` is the workspace id) to its jailed canonical path.
pub fn remote_worktree_path(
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
