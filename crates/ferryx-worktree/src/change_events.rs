//! Worktree change event types, wire error constants, and the process-wide emitter hook.
//!
//! `ferryx-worktree` itself is GUI-agnostic: headless CLI binaries and unit tests leave the
//! emitter unregistered (so [`emit_worktree_changed`] is a no-op), while the Tauri desktop host
//! registers its `AppHandle`-backed emitter once on startup via
//! [`register_worktree_change_emitter`].

use crate::model::WorktreeIdentity;
use ferryx_foundation::ipc_error::IpcError;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const WORKTREE_CHANGED_EVENT: &str = "worktree_changed";

/// Wire code of a git write refused because HEAD is not the expected sha.
pub const GIT_HEAD_MOVED: &str = "GIT_HEAD_MOVED";
/// Wire code of a git write refused because the expected branch is not checked out.
pub const GIT_BRANCH_MOVED: &str = "GIT_BRANCH_MOVED";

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

/// Callback invoked when a worktree change event should be delivered to the host UI.
pub type WorktreeChangeEmitter =
    Arc<dyn Fn(String, WorktreeIdentity, WorktreeChangeKind) -> Result<(), IpcError> + Send + Sync>;

static WORKTREE_CHANGE_EMITTER: RwLock<Option<WorktreeChangeEmitter>> = RwLock::new(None);

/// Registers the process-wide emitter called by [`emit_worktree_changed`].
pub fn register_worktree_change_emitter(emitter: WorktreeChangeEmitter) {
    *WORKTREE_CHANGE_EMITTER.write() = Some(emitter);
}

/// Delivers one worktree change to the registered host emitter, or succeeds as a no-op when no
/// emitter is registered (headless CLI or unit tests).
pub fn emit_worktree_changed(
    workspace_id: String,
    worktree: WorktreeIdentity,
    kind: WorktreeChangeKind,
) -> Result<(), IpcError> {
    let emitter = WORKTREE_CHANGE_EMITTER.read().clone();
    match emitter {
        Some(emitter) => emitter(workspace_id, worktree, kind),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_emit_is_a_noop() {
        let identity = WorktreeIdentity {
            ws_id: "ws-1".into(),
            slug: "feat".into(),
        };
        assert!(
            emit_worktree_changed("ws-1".into(), identity, WorktreeChangeKind::Updated).is_ok()
        );
    }
}
