//! Sessions proxied from paired hosts: outcomes, retries and stream bridging.

use super::*;

/// Carries a paired host's WebSocket messages over the local socket, each as a kind byte
/// (`0x01` binary, `0x02` text, `0x00` closed), a big-endian length and the payload.
pub(super) async fn bridge_paired_message_stream<R, W>(
    mut uds_read: R,
    mut uds_write: W,
    socket: crate::paired_host::secure_http::PairedSocket,
    _lease: crate::paired_host::inventory::CredentialLease,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let (mut ws_tx, mut ws_rx) = socket.split();

    // Resolves to true when the local side ended (EOF, a read error, a close frame or a bad
    // frame). That always closes the socket, so the remote job and this lease end now rather
    // than at the next output.
    let mut inbound = ferryx_foundation::task::spawn(async move {
        let mut header = [0u8; 5];
        let cli_ended = loop {
            if uds_read.read_exact(&mut header).await.is_err() {
                break true;
            }
            let kind = header[0];
            let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if kind == 0x00 || len > crate::remote::attach_crypto::MAX_ATTACH_FRAME {
                break true;
            }
            let mut payload = vec![0u8; len];
            if uds_read.read_exact(&mut payload).await.is_err() {
                break true;
            }
            let msg = match kind {
                0x01 => WsMessage::Binary(payload.into()),
                0x02 => match String::from_utf8(payload) {
                    Ok(text) => WsMessage::Text(text.into()),
                    Err(_) => break true,
                },
                _ => break true,
            };
            if ws_tx.send(msg).await.is_err() {
                break false;
            }
        };
        let _ = ws_tx.send(WsMessage::Close(None)).await;
        cli_ended
    });

    let mut inbound_done = false;
    loop {
        let msg = tokio::select! {
            msg = ws_rx.next() => msg,
            cli_ended = &mut inbound, if !inbound_done => {
                // With the CLI gone nobody reads further output. A failed upstream send only
                // means the socket is closing: keep reading so its exit frame still arrives.
                if matches!(cli_ended, Ok(true)) {
                    return;
                }
                inbound_done = true;
                continue;
            }
        };
        let Some(msg) = msg else {
            break;
        };
        let (kind, payload): (u8, Vec<u8>) = match msg {
            Ok(WsMessage::Binary(bytes)) => (0x01, bytes.to_vec()),
            Ok(WsMessage::Text(text)) => (0x02, text.as_bytes().to_vec()),
            Ok(WsMessage::Close(_)) | Err(_) => {
                let _ = uds_write.write_all(&[0u8; 5]).await;
                let _ = uds_write.flush().await;
                break;
            }
            Ok(_) => continue,
        };
        let Ok(len) = u32::try_from(payload.len()) else {
            break;
        };
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&payload);
        if uds_write.write_all(&frame).await.is_err() || uds_write.flush().await.is_err() {
            break;
        }
    }
    inbound.abort();
}

impl DaemonServer {
    /// The session's foreground agent left, as proven by evidence gathered while `through` was
    /// its newest OSC 7501 revision: drops the transient records applied by then, under the
    /// mirror lock; the output hub publishes the summary afterwards, as for an acknowledgement.
    pub(super) fn program_exited(&self, session_id: &str, through: u64) {
        self.terminal_service
            .output_hub()
            .program_exited(session_id, through);
    }

    /// A paired session id is handled by this daemon's own paired runtime unless an older
    /// generation kept it across an upgrade and still serves it (todo 8): then it is routed.
    pub(super) fn serves_paired_here(&self, session_id: &str) -> bool {
        crate::terminal::paired_runtime::Runtime::owns(session_id)
            && self
                .session_router
                .find_legacy_peer_for_session(session_id)
                .is_none()
    }

    /// Input fencing (todo 12): maps this connection's peer to its input device identity.
    /// A local desktop/CLI names its PID; a peer without a resolvable process (a pane
    /// process, an unresolved transport) is an agent and never acquires the right.
    pub(super) fn input_device_for(
        origin: crate::daemon::supervisor_peer::PeerOrigin,
    ) -> crate::daemon::input_fencing::InputDevice {
        use crate::daemon::input_fencing::InputDevice;
        use crate::daemon::supervisor_peer::PeerOrigin;
        match origin {
            PeerOrigin::Process(peer) => InputDevice::LocalClient(peer.pid),
            PeerOrigin::Unknown | PeerOrigin::TokenAuthenticated => {
                InputDevice::Agent("unresolved-local".to_string())
            }
        }
    }

    /// Runs the input-fence check for one local/paired write and builds the refusal when a
    /// device holds the right. `Some(response)` means the bytes were not written; `None` lets
    /// the caller write. Terminal reports are classified by the caller's `kind`.
    pub(super) fn input_fence_refusal(
        &self,
        session_id: &str,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        kind: crate::daemon::input_fencing::InputKind,
    ) -> Option<DaemonResponse> {
        use crate::daemon::input_fencing::{input_fence, InputFenceVerdict};
        // After a committed handover the only writer here is the successor, forwarding input it
        // has already fenced for the real device; its own pid must not count as a second device.
        if self.handover_manager.is_draining() {
            return None;
        }
        let device = Self::input_device_for(origin);
        match input_fence()
            .lock()
            .admit_and_note(session_id, &device, kind)
        {
            InputFenceVerdict::Admitted { .. } => None,
            InputFenceVerdict::Held { holder } => Some(DaemonResponse::Error {
                message: format!("Another device is viewing this session ({})", holder.device),
                code: Some(crate::daemon::input_fencing::INPUT_HELD_CODE.to_string()),
                details: Some(crate::daemon::input_fencing::input_held_details(&holder)),
            }),
        }
    }

    /// The recovery outcome of paired proxy `session_id`, asked of the older generation that kept
    /// it across an upgrade when there is one. `None` when no proxy runs for it.
    pub(super) async fn paired_outcome(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::terminal::paired_runtime::PairedRecoveryOutcome>, String> {
        let Some(peer) = self.session_router.find_legacy_peer_for_session(session_id) else {
            let paired = self.terminal_service.paired();
            return Ok(paired.recovery_outcome(session_id).filter(|outcome| {
                paired.contains(session_id) || outcome.state == "affirmative_exit"
            }));
        };
        match peer
            .send_request(&DaemonRequest::PairedRecoveryOutcome {
                backend_session_id: session_id.to_owned(),
            })
            .await?
        {
            DaemonResponse::PairedRecoveryOutcomeResult { outcome } => Ok(outcome),
            other => Err(format!("Legacy peer paired outcome failed: {other:?}")),
        }
    }

    /// Answers `RemoteSessionDetails` for a paired proxy. A pane opened on an SSH target's own
    /// daemon has no SSH helper session, which must not read as one an older version started.
    pub(super) async fn paired_session_details(&self, session_id: &str) -> DaemonResponse {
        use crate::terminal::paired_runtime::PairedSessionStatus;
        let outcome = match self.paired_outcome(session_id).await {
            Ok(outcome) => outcome,
            Err(message) => return daemon_error(message),
        };
        // Only the daemon that owns the proxy may move the pane.
        let restored = if self.serves_paired_here(session_id) {
            Box::pin(
                self.session_service
                    .restored_ssh_pane_status(session_id, outcome.as_ref()),
            )
            .await
        } else {
            None
        };
        let paired = restored.or_else(|| match outcome {
            Some(outcome) => Some(PairedSessionStatus::from(&outcome)),
            None => self
                .terminal_service
                .paired()
                .descriptor(session_id)
                .map(|_| PairedSessionStatus::owner_unavailable()),
        });
        DaemonResponse::RemoteSessionDetailsOk {
            details: None,
            legacy_direct_ssh: false,
            paired,
        }
    }

    /// Answers `RetryRemoteSession` for a paired proxy, on the daemon that owns it.
    pub(super) async fn retry_paired_session(&self, session_id: &str) -> DaemonResponse {
        if let Some(peer) = self.session_router.find_legacy_peer_for_session(session_id) {
            let outcome = match self.paired_outcome(session_id).await {
                Ok(Some(outcome)) => outcome,
                Ok(None) => return daemon_error("OWNER_UNAVAILABLE"),
                Err(message) => return daemon_error(message),
            };
            return match peer
                .send_request(&DaemonRequest::RetryPairedSession {
                    backend_session_id: session_id.to_owned(),
                    daemon_epoch: outcome.daemon_epoch,
                    incarnation: outcome.incarnation,
                    takeover: false,
                })
                .await
            {
                Ok(DaemonResponse::RetryPairedSessionResult { admitted: true, .. }) => {
                    DaemonResponse::RetryRemoteSessionOk
                }
                Ok(other) => {
                    daemon_error(format!("Legacy peer refused the paired retry: {other:?}"))
                }
                Err(message) => daemon_error(message),
            };
        }
        if let Err(error) = self.validate_session_ssh_target(session_id).await {
            return DaemonResponse::Error {
                message: error.message,
                code: Some(error.code.to_string()),
                details: error.details,
            };
        }
        let paired = self.terminal_service.paired();
        let Some(descriptor) = paired.descriptor(session_id) else {
            return DaemonResponse::Error {
                message: format!("Session '{session_id}' not found"),
                code: Some("SESSION_NOT_FOUND".into()),
                details: None,
            };
        };
        match self.rearm_paired_proxy(session_id, descriptor) {
            Ok(()) => DaemonResponse::RetryRemoteSessionOk,
            Err(error) => DaemonResponse::PairedHostOperationError { error },
        }
    }

    pub fn rearm_paired_proxy(
        &self,
        session_id: &str,
        descriptor: crate::terminal::paired_daemon::Descriptor,
    ) -> Result<(), crate::paired_host::client::ClientError> {
        self.terminal_service
            .paired()
            .get_or_rearm(
                descriptor,
                self.terminal_service.output_hub().clone(),
                self.paired_hosts.clone(),
                self.desktop_geometry(session_id),
            )
            .map(|_| ())
    }

    /// Answers `RetryPairedSession` for a proxy no older generation owns. A daemon that replaced
    /// another one without a handover holds only the stored descriptor, so the pane's first retry
    /// installs the proxy; `retry_owned` then checks the caller's tuple as for any other owner.
    pub(super) async fn retry_owned_paired_session(
        &self,
        session_id: &str,
        daemon_epoch: &str,
        incarnation: &str,
        takeover: bool,
    ) -> Result<crate::terminal::paired_runtime::RetryOwnedResult, &'static str> {
        use crate::terminal::paired_runtime::RetryOwnedResult;
        let paired = self.terminal_service.paired();
        let exited = paired
            .recovery_outcome(session_id)
            .is_some_and(|outcome| outcome.state == "affirmative_exit");
        if !paired.contains(session_id) && !exited && !self.handover_manager.is_draining() {
            if let Some(descriptor) = paired.descriptor(session_id) {
                if let Err(error) = self.rearm_paired_proxy(session_id, descriptor) {
                    return Ok(match error.code.as_str() {
                        "PAIRED_HOST_STALE_GENERATION" | "INVALID_REQUEST" => {
                            RetryOwnedResult::blocked(&error.code)
                        }
                        _ => RetryOwnedResult::owner_unavailable(),
                    });
                }
            }
        }
        let result = paired
            .retry_owned(session_id, daemon_epoch, incarnation, takeover)
            .await?;
        if !result.admitted {
            return Ok(result);
        }
        // The caller replays `connected` only for an attached proxy. Answering while this one
        // still dials, as it does right after a handover too, would leave the pane waiting for its
        // next retry.
        let Some(mut outcome) = paired.subscribe_recovery_outcome(session_id) else {
            return Ok(result);
        };
        if outcome.borrow().state != "owner_unavailable" {
            return Ok(result);
        }
        let settled = tokio::time::timeout(
            PAIRED_ATTACH_WAIT,
            outcome.wait_for(|outcome| outcome.state != "owner_unavailable"),
        )
        .await
        .is_ok();
        if !settled {
            return Ok(result);
        }
        // Reads how the attach above ended; it must never start a second takeover.
        paired
            .retry_owned(session_id, daemon_epoch, incarnation, false)
            .await
    }

    /// Answers `ReleaseRetainedSession`. Kept out of `handle_client_on_transport`, whose poll frame
    /// is already ~1.4 MB in an unoptimized build (see `DAEMON_WORKER_STACK_BYTES`).
    pub(super) async fn release_retained_session(&self, session_id: &str) -> DaemonResponse {
        if !self.handover_manager.is_draining() {
            DaemonResponse::Error {
                code: Some("NOT_DRAINING".to_string()),
                message: format!(
                    "Refusing to release retained session '{session_id}': daemon is not draining"
                ),
                details: None,
            }
        } else if crate::terminal::paired_runtime::Runtime::owns(session_id) {
            match self.terminal_service.paired().detach(session_id).await {
                Ok(()) => {
                    self.terminal_service
                        .output_hub()
                        .remove_session(session_id);
                    self.session_service.unwatch_agent_session(session_id);
                    self.session_service.release_session_ownership(session_id);
                    self.handover_manager
                        .check_retirement_if_empty(&self.terminal_service);
                    DaemonResponse::ReleaseRetainedSessionOk
                }
                Err(error) => DaemonResponse::Error {
                    code: Some("RELEASE_FAILED".to_string()),
                    message: format!(
                        "Failed to detach retained paired session '{session_id}': {error}"
                    ),
                    details: None,
                },
            }
        } else if self.terminal_service.remote().contains(session_id) {
            match self
                .terminal_service
                .remote()
                .release_local(session_id)
                .await
            {
                Ok(()) => {
                    self.session_service.unwatch_agent_session(session_id);
                    self.session_service.release_session_ownership(session_id);
                    self.handover_manager
                        .check_retirement_if_empty(&self.terminal_service);
                    DaemonResponse::ReleaseRetainedSessionOk
                }
                Err(error) => DaemonResponse::Error {
                    code: Some("RELEASE_FAILED".to_string()),
                    message: format!(
                        "Failed to release retained SSH session '{session_id}': {error}"
                    ),
                    details: None,
                },
            }
        } else {
            DaemonResponse::Error {
                code: Some("SESSION_NOT_OWNED".to_string()),
                message: format!(
                    "Retained session '{session_id}' is not an SSH or paired session owned by this daemon"
                ),
                details: None,
            }
        }
    }
}
