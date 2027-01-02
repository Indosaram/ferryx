//! Tells the phones and this machine's windows which layout documents changed, whoever wrote them.

use super::store::LayoutChange;
use crate::daemon::protocol::DaemonRemoteEvent;
use crate::daemon::session_service::DaemonSessionService;
use std::sync::Weak;
use tokio::sync::broadcast;

/// The desktop event of one changed layout document.
const WORKSPACE_LAYOUT_CHANGED_EVENT: &str = "workspace_layout_changed";

/// The event for one changed layout document (or all worktrees of `workspace_id` when
/// `worktree_key` is `None`).
pub(crate) fn workspace_layout_changed_event(
    workspace_id: &str,
    worktree_key: Option<&str>,
    revision: u64,
) -> DaemonRemoteEvent {
    DaemonRemoteEvent {
        event: WORKSPACE_LAYOUT_CHANGED_EVENT.into(),
        payload: serde_json::json!({
            "workspaceId": workspace_id,
            "worktreeKey": worktree_key,
            "revision": revision.to_string(),
        }),
    }
}

/// The event for a window that may have missed a change: it reads every document again.
pub fn read_layouts_again_event() -> DaemonRemoteEvent {
    DaemonRemoteEvent {
        event: WORKSPACE_LAYOUT_CHANGED_EVENT.into(),
        payload: serde_json::json!({ "workspaceId": null }),
    }
}

impl DaemonSessionService {
    /// Announces what the store reports on `changes` for as long as the service lives.
    pub async fn announce_layout_changes(
        service: Weak<Self>,
        mut changes: broadcast::Receiver<LayoutChange>,
    ) {
        loop {
            let change = match changes.recv().await {
                Ok(change) => change,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Reading again covers the changes still queued, too.
                    changes = changes.resubscribe();
                    LayoutChange::read_again()
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            // The wait must not keep a daemon that stops alive.
            let Some(service) = service.upgrade() else {
                return;
            };
            service.announce_layout_change(change);
        }
    }

    fn announce_layout_change(&self, change: LayoutChange) {
        let machine_events = &self.workspace_service.machine_events;
        let event = match change.workspace_id {
            Some(workspace_id) => {
                let revision = change.revision.to_string();
                // A phone's tunnel answers one request at a time, so it cannot park on the document.
                machine_events.publish(
                    "workspaceLayoutChanged",
                    Some(&workspace_id),
                    None,
                    serde_json::json!({
                        "worktreeKey": change.worktree_key,
                        "revision": revision,
                    }),
                );
                workspace_layout_changed_event(
                    &workspace_id,
                    change.worktree_key.as_deref(),
                    change.revision,
                )
            }
            None => {
                machine_events.publish("inventoryInvalidated", None, None, serde_json::json!({}));
                read_layouts_again_event()
            }
        };
        // No window is open: the next one reads every document anyway.
        let _ = self.remote_event_tx.send(event);
    }
}
