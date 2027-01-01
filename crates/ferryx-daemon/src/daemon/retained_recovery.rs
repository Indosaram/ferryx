use super::{DaemonSessionService, DurableRemoteSession};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};

pub(super) enum RetainedSource {
    Paired(crate::terminal::paired_daemon::Descriptor),
    Ssh(Box<DurableRemoteSession>),
}

/// Why no retained source was loaded.
pub(super) enum RetainedSourceError {
    /// The record table was read and holds nothing restorable for the session: no record, or one
    /// marked terminal. Once its predecessor has exited, nothing will ever restore it.
    Absent(String),
    /// The answer is unknown (the table could not be read, or a paired descriptor is not loaded);
    /// it says nothing about the session.
    Unavailable(String),
}

impl std::fmt::Display for RetainedSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(message) | Self::Unavailable(message) => f.write_str(message),
        }
    }
}

impl From<RetainedSourceError> for String {
    fn from(error: RetainedSourceError) -> Self {
        error.to_string()
    }
}

impl DaemonSessionService {
    pub(super) async fn load_retained_source(
        &self,
        id: &str,
    ) -> Result<RetainedSource, RetainedSourceError> {
        if crate::terminal::paired_runtime::Runtime::owns(id) {
            let descriptor = self
                .terminal_service
                .paired()
                .descriptor(id)
                .ok_or_else(|| {
                    RetainedSourceError::Unavailable(
                        "Retained paired session descriptor is unavailable".to_owned(),
                    )
                })?;
            Ok(RetainedSource::Paired(descriptor))
        } else {
            let path = self.remote_sessions_path.clone();
            // Only a table that was read and parsed, or one that was never written into a session
            // directory that exists, can prove a session has no record. A missing session
            // directory, or a corrupt file the loader quarantined, reads as no session at all and
            // proves nothing about this one, so the route is kept.
            let records: Option<Vec<DurableRemoteSession>> =
                ferryx_foundation::blocking::run_blocking(move || {
                    let (session, quarantined) =
                        crate::session::load_session_reporting_corruption(&path)?;
                    let Some(mut session) = session else {
                        let never_written = quarantined.is_none()
                            && path.parent().is_some_and(std::path::Path::is_dir)
                            && matches!(
                                std::fs::symlink_metadata(&path),
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound
                            );
                        return Ok(never_written.then(Vec::new));
                    };
                    let value = session
                        .extra
                        .remove("remoteSessions")
                        .unwrap_or_else(|| serde_json::json!([]));
                    serde_json::from_value(value).map(Some).map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                    })
                })
                .await
                .map_err(|error| RetainedSourceError::Unavailable(error.to_string()))?;
            let records = records.ok_or_else(|| {
                RetainedSourceError::Unavailable(
                    "The retained SSH session table is missing or unreadable".to_owned(),
                )
            })?;
            let record = records
                .into_iter()
                .find(|record| record.descriptor.backend_session_id == id)
                .ok_or_else(|| {
                    RetainedSourceError::Absent(
                        "Retained SSH session descriptor is unavailable".to_owned(),
                    )
                })?;
            if record.terminal {
                return Err(RetainedSourceError::Absent(
                    "Retained SSH session has already exited".to_owned(),
                ));
            }
            Ok(RetainedSource::Ssh(Box::new(record)))
        }
    }

    fn restore_retained_source(
        &self,
        id: &str,
        source: RetainedSource,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> Result<(), String> {
        match source {
            RetainedSource::Paired(descriptor) => {
                self.terminal_service
                    .paired()
                    .get_or_rearm(
                        descriptor,
                        self.terminal_service.output_hub().clone(),
                        paired_hosts.clone(),
                        self.desktop_geometry(id),
                    )
                    .map_err(|error| error.code)?;
            }
            RetainedSource::Ssh(record) => {
                let mut record = *record;
                record.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(0);
                self.ensure_agent_sink();
                self.session_router.register_workspace(
                    id,
                    &record.descriptor.config.project_id,
                    Some(self.ssh_store_path.clone()),
                );
                let baseline = DurableRemoteSession {
                    descriptor: record.descriptor.clone(),
                    metadata: record.metadata.clone(),
                    terminal: false,
                };
                if let Some(metadata) = record.metadata {
                    self.session_metadata
                        .write()
                        .insert(id.to_owned(), metadata);
                }
                let (restore_cols, restore_rows) = (record.descriptor.cols, record.descriptor.rows);
                if let Err(error) = self
                    .terminal_service
                    .remote()
                    .restore_background(record.descriptor)
                {
                    self.session_router.remove_workspace(id);
                    self.session_metadata.write().remove(id);
                    return Err(error.to_string());
                }
                // Only a restored session may advertise a desktop baseline; recording it first left
                // an entry behind on every failed restore.
                if restore_cols > 0 && restore_rows > 0 {
                    self.record_desktop_geometry(id, restore_cols, restore_rows);
                }
                self.watch_remote_session_with_baseline(id, Some(baseline))?;
                self.watch_agent_session(id);
            }
        }
        Ok(())
    }

    pub async fn recover_retained_session(
        &self,
        id: &str,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> Result<(), String> {
        if self
            .session_router
            .find_legacy_peer_for_session(id)
            .is_none()
        {
            return Ok(());
        }
        let _recovery = self.session_router.recovery_lock.lock().await;
        self.recover_retained_session_locked(id, paired_hosts).await
    }

    /// Runs dead-predecessor retained-session recovery while the caller already holds
    /// `self.session_router.recovery_lock`.
    pub(crate) async fn recover_retained_session_locked(
        &self,
        id: &str,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> Result<(), String> {
        let Some(peer) = self.session_router.find_legacy_peer_for_session(id) else {
            return Ok(());
        };
        let handover = self
            .handover_manager
            .upgrade()
            .ok_or_else(|| "HOST_UNAVAILABLE".to_owned())?;
        let _retirement = handover
            .retain_request_for("retained recovery", self.terminal_service.clone())?;
        if !peer.confirmed_dead().await {
            return Ok(());
        }
        let source = match self.load_retained_source(id).await {
            Ok(source) => source,
            Err(RetainedSourceError::Absent(reason)) => {
                // The generation that ran it has exited and nothing can restore it, so the session
                // ended: a local terminal dies with its daemon. Keeping the route only made every
                // later request for the id dial a socket that is gone; without it they answer
                // SESSION_NOT_FOUND, and a dead generation left routing nothing is dropped.
                if let Err(error) = self.session_router.forget_dead_route(&peer, id).await {
                    tracing::warn!(session_id = id, %error, "Dropped an ended session's route to an exited daemon but could not persist it");
                }
                // A chain of generations can route the same id: the next one now answers for it.
                if self
                    .session_router
                    .find_legacy_peer_for_session(id)
                    .is_some()
                {
                    return Ok(());
                }
                return Err(reason);
            }
            Err(error) => return Err(error.into()),
        };
        self.restore_retained_source(id, source, paired_hosts)?;
        if let Err(error) = self.session_router.forget_dead_route(&peer, id).await {
            tracing::warn!(session_id = id, %error, "Recovered retained session but could not prune its legacy route");
        }
        Ok(())
    }

    /// Cooperatively drains a single retained SSH or paired session from a live retiring
    /// predecessor daemon so the predecessor can reach zero live sessions and exit promptly.
    ///
    /// Preconditions enforced before releasing anything:
    /// 1. The local durable descriptor must already be present and non-terminal on this successor
    ///    (never ask the predecessor to release a session we cannot restore).
    /// 2. The predecessor must explicitly confirm `ReleaseRetainedSessionOk` (which only succeeds
    ///    while the predecessor is `Draining` and has already detached its local controller).
    ///
    /// Returns `Ok(true)` if the session was drained and adopted locally, or `Ok(false)` if the
    /// session stayed on the predecessor (e.g. older predecessor without support, or missing
    /// local descriptor).
    pub(crate) async fn drain_retained_session(
        &self,
        id: &str,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> Result<bool, String> {
        if self
            .session_router
            .find_legacy_peer_for_session(id)
            .is_none()
        {
            return Ok(false);
        }
        let _recovery = self.session_router.recovery_lock.lock().await;
        self.drain_retained_session_locked(id, paired_hosts).await
    }

    /// [`Self::drain_retained_session`] while the caller already holds
    /// `self.session_router.recovery_lock`.
    pub(crate) async fn drain_retained_session_locked(
        &self,
        id: &str,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> Result<bool, String> {
        let Some(peer) = self.session_router.find_legacy_peer_for_session(id) else {
            return Ok(false);
        };
        let handover = self
            .handover_manager
            .upgrade()
            .ok_or_else(|| "HOST_UNAVAILABLE".to_owned())?;
        let _retirement = handover
            .retain_request_for("retained recovery", self.terminal_service.clone())?;

        // Verify we have a restorable descriptor BEFORE asking the predecessor to release.
        let source = match self.load_retained_source(id).await {
            Ok(source) => source,
            Err(reason) => {
                tracing::debug!(session_id = id, %reason, "Skipping cooperative drain; descriptor unavailable");
                return Ok(false);
            }
        };

        let response = match peer
            .send_request(&DaemonRequest::ReleaseRetainedSession {
                session_id: id.to_owned(),
            })
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                tracing::debug!(session_id = id, %error, "Cooperative drain request could not reach predecessor");
                return Ok(false);
            }
        };

        if !matches!(response, DaemonResponse::ReleaseRetainedSessionOk) {
            tracing::debug!(
                session_id = id,
                ?response,
                "Predecessor declined cooperative retained session release"
            );
            return Ok(false);
        }

        self.restore_retained_source(id, source, paired_hosts)?;
        peer.remove_session(id);
        if let Err(error) = peer.persist_sessions().await {
            tracing::warn!(session_id = id, %error, "Drained retained session but could not prune its legacy route");
        }
        Ok(true)
    }

    /// Cooperatively drains all retained SSH/paired sessions across all adopted legacy peers.
    pub async fn drain_retained_sessions(
        &self,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> usize {
        let mut drained = 0usize;
        let peers = self.session_router.legacy_peers();
        let holding = peers
            .iter()
            .filter(|peer| !peer.session_ids().is_empty())
            .count();
        if holding >= 2 {
            tracing::warn!(
                predecessors = holding,
                "Older daemon generations still hold retained sessions; each one stays running until its sessions are drained or closed"
            );
        }
        for peer in peers {
            for session_id in peer.session_ids() {
                match self.drain_retained_session(&session_id, paired_hosts).await {
                    Ok(true) => {
                        drained += 1;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(session_id = %session_id, %error, "Cooperative drain of retained session failed");
                    }
                }
            }
        }
        drained
    }
}
