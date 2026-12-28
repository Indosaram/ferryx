//! Closes of paired sessions that the owner has not answered yet. The intent is on disk before
//! the close is answered, and is sent with one request id until the owner says yes or no. An
//! older daemon never opens the file.

use super::session_service::{DaemonSessionService, RemoteSnapshotFileLock};
use crate::paired_host::client::{
    ClientError, MachineClient, Operation, OperationRequest, OperationResponse, OperationResult,
};
use crate::paired_host::fleet_watcher::FleetChange;
use crate::remote::machine_protocol::{RemoteTerminalTarget, SharedTab};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::scoped_contracts::Epoch;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

const FILE_NAME: &str = "paired-close-intents.v1.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseIntent {
    pub host_id: String,
    pub generation: Epoch,
    pub target: RemoteTerminalTarget,
    pub request_id: String,
    /// This daemon's ids for the session: the proxy and the ids it replaced.
    pub local_ids: Vec<String>,
}

impl CloseIntent {
    /// Whether a layout leaf named `id` shows the session being closed.
    fn names(&self, id: &str) -> bool {
        id == self.target.session_id
            || self.local_ids.iter().any(|local| local == id)
            || id == format!("ssh-pending:{}:{}", self.host_id, self.target.session_id)
    }
}

fn load(path: &Path) -> Result<Vec<CloseIntent>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("PAIRED_CLOSE_PARSE: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("PAIRED_CLOSE_READ: {error}")),
    }
}

/// Blocking. Replaces the file atomically under a lock shared with a draining predecessor.
fn update(path: &Path, change: impl FnOnce(&mut Vec<CloseIntent>)) -> Result<(), String> {
    let _lock = RemoteSnapshotFileLock::acquire(&path.with_extension("lock"))
        .map_err(|error| format!("PAIRED_CLOSE_LOCK: {error}"))?;
    let mut intents = load(path)?;
    change(&mut intents);
    let bytes = serde_json::to_vec(&intents).map_err(|error| error.to_string())?;
    let staged = path.with_extension("tmp");
    super::paired_ssh_panes::write_synced(&staged, &bytes)
        .and_then(|()| std::fs::rename(&staged, path))
        .map_err(|error| format!("PAIRED_CLOSE_WRITE: {error}"))
}

impl DaemonSessionService {
    fn close_intents_path(&self) -> std::path::PathBuf {
        self.paired_ssh_aliases_path().with_file_name(FILE_NAME)
    }

    pub async fn close_intents(&self) -> Vec<CloseIntent> {
        let path = self.close_intents_path();
        ferryx_foundation::blocking::run_blocking(move || {
            load(&path).map_err(IpcError::internal)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Could not read the pending closes");
            Vec::new()
        })
    }

    async fn change_intents(
        &self,
        change: impl FnOnce(&mut Vec<CloseIntent>) + Send + 'static,
    ) -> Result<(), String> {
        let path = self.close_intents_path();
        ferryx_foundation::blocking::run_blocking(move || {
            update(&path, change).map_err(IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())
    }

    /// A user close of a paired proxy. Succeeds once the intent is on disk and the owner has not
    /// refused; an owner that cannot be reached is told later.
    pub(super) async fn close_with_intent(&self, session_id: &str) -> Result<(), String> {
        let Some(descriptor) = self.terminal_service.paired().descriptor(session_id) else {
            let known = self.close_intents().await;
            return if known.iter().any(|intent| intent.names(session_id)) {
                Ok(())
            } else {
                Err("PAIRED_DESCRIPTOR_MISSING".into())
            };
        };
        let intent = CloseIntent {
            host_id: descriptor.host_id,
            generation: descriptor.generation,
            target: descriptor.target,
            request_id: uuid::Uuid::new_v4().to_string(),
            local_ids: vec![session_id.to_owned()],
        };
        let saved = intent.clone();
        self.change_intents(move |intents| intents.push(saved)).await?;
        if let Err(error) = self.terminal_service.close_session(session_id).await {
            tracing::warn!(session_id, %error, "Could not detach a closed paired proxy");
        }
        self.terminal_service.paired().remove_descriptor(session_id);
        self.forget_paired_ssh_pane(session_id).await;
        self.release_session_ownership(session_id);
        self.session_removed(session_id);
        self.agent_states.remove(session_id);
        self.send_close_intent(&intent).await
    }

    /// An error is the owner's refusal, or the daemon failing to reach its own host list.
    async fn send_close_intent(&self, intent: &CloseIntent) -> Result<(), String> {
        let Some(service) = self.paired_hosts.lock().clone() else {
            return Ok(());
        };
        let Ok(hosts) = service.list().await else {
            return Ok(());
        };
        // A removed host can never be told.
        let listed = hosts.iter().any(|host| host.host_id == intent.host_id);
        let refused = if listed {
            match crate::ssh::daemon_route::close_session_as(
                &service,
                &intent.host_id,
                intent.generation,
                &intent.target,
                true,
                &intent.request_id,
            )
            .await
            {
                Ok(()) => None,
                Err(error)
                    if error.ambiguous
                        || matches!(
                            error.code.as_str(),
                            "HOST_UNAVAILABLE"
                                | "TIMEOUT"
                                | "OPERATION_OUTCOME_UNKNOWN"
                                | "MACHINE_SERVICE_UNAVAILABLE"
                        ) =>
                {
                    return Ok(());
                }
                Err(error) => Some(error.code),
            }
        } else {
            None
        };
        let done = intent.request_id.clone();
        self.change_intents(move |intents| intents.retain(|other| other.request_id != done))
            .await?;
        match refused {
            None => {
                self.remove_panes_of(intent.local_ids.clone()).await;
                Ok(())
            }
            Some(code) => Err(code),
        }
    }

    /// Sends every pending close; a refused one is reported to the desktop with its reason.
    pub async fn flush_close_intents(&self) {
        for intent in self.close_intents().await {
            if let Err(reason) = self.send_close_intent(&intent).await {
                tracing::warn!(host_id = %intent.host_id, %reason, "The owner refused a close");
                let _ = self.remote_event_tx.send(super::protocol::DaemonRemoteEvent {
                    event: "paired-close-refused".into(),
                    payload: serde_json::json!({
                        "hostId": intent.host_id,
                        "sessionId": intent.target.session_id,
                        "reason": reason,
                    }),
                });
            }
        }
    }

    /// Retries on every inventory change and every change of the paired hosts.
    pub(super) fn spawn_close_intent_sender(
        self: &Arc<Self>,
        mut changes: tokio::sync::broadcast::Receiver<FleetChange>,
    ) {
        let owner = Arc::downgrade(self);
        let hosts = self.paired_hosts.lock().clone();
        let Some(mut hosts) = hosts.map(|service| service.subscribe_authority()) else {
            return;
        };
        ferryx_foundation::task::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                let Some(service) = owner.upgrade() else {
                    return;
                };
                service.flush_close_intents().await;
                drop(service);
                tokio::select! {
                    change = changes.recv() => {
                        if matches!(change, Err(RecvError::Closed)) {
                            return;
                        }
                    }
                    changed = hosts.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }

    /// A desktop's operation on a paired host, with the same rules for its layout documents.
    pub(crate) async fn paired_operation(
        &self,
        hosts: &crate::paired_host::service::PairedHostService,
        request: OperationRequest,
    ) -> Result<OperationResponse, ClientError> {
        if matches!(request.operation, Operation::LayoutPut { .. }) {
            self.flush_close_intents().await;
            let waiting = self.close_intents().await;
            if waiting.iter().any(|intent| intent.host_id == request.host_id) {
                return Err(ClientError::local("HOST_UNAVAILABLE"));
            }
        }
        let mut response = MachineClient::new().execute(hosts, request).await?;
        if let OperationResult::Layout(layout) | OperationResult::LayoutConflict(layout) =
            &mut response.result
        {
            self.hide_closing(&mut layout.tabs).await;
        }
        Ok(response)
    }

    /// Leaves of sessions being closed are not served. Stored documents stay as they are.
    pub async fn hide_closing(&self, tabs: &mut Vec<SharedTab>) {
        let intents = self.close_intents().await;
        if !intents.is_empty() {
            super::pane_continuity::recovery::remove_leaves(tabs, &|id| {
                intents.iter().any(|intent| intent.names(id))
            });
        }
    }
}
