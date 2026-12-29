//! Per-connection entry points: transports, peer admission and request framing.

use super::*;

/// Resolves once the connection's reader reaches EOF or an error, i.e. the client is gone. The
/// probe only fills the buffer and never consumes bytes: when a pipelined request arrives
/// instead it stays buffered for the next `read_line` and this future never resolves.
pub async fn wait_for_disconnect<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) {
    let eof = std::future::poll_fn(|cx| {
        std::pin::Pin::new(&mut *reader)
            .poll_fill_buf(cx)
            .map(|filled| filled.map_or(true, |buf| buf.is_empty()))
    })
    .await;
    if !eof {
        std::future::pending::<()>().await;
    }
}

/// Uncertain-write fixture (QA builds only): after a remote write reached the remote PTY,
/// park before WriteOk while QaWriteAckHold is armed for the session. The park ends on
/// release (returns true: send WriteOk) or when the connection's reader reaches EOF/error
/// (returns false: the client is gone and the WriteOk is dropped), so a disconnected client
/// never leaves the connection task parked. The EOF probe only fills the buffer and never
/// consumes bytes; a pipelined request keeps the park waiting on release alone.
#[cfg(feature = "local-split-qa")]
pub async fn qa_hold_write_ack<R: tokio::io::AsyncBufRead + Unpin>(
    session_id: &str,
    reader: &mut R,
) -> bool {
    let Some(release) = ferryx_foundation::qa_barrier::write_ack_hold().applied(session_id) else {
        return true;
    };
    tokio::select! {
        _ = release.notified() => true,
        _ = wait_for_disconnect(reader) => false,
    }
}

#[cfg(not(feature = "local-split-qa"))]
pub async fn qa_hold_write_ack<R>(_session_id: &str, _reader: &mut R) -> bool {
    true
}

/// Capacity a connection keeps in its request line and response buffers between requests. One
/// large frame (a paste, a big snapshot) must not pin its peak allocation for the connection's
/// whole life; ordinary frames still reuse the buffers without reallocating.
pub(super) const CONNECTION_BUFFER_RETAIN: usize = 64 * 1024;

impl DaemonServer {
    pub async fn handle_client<S>(self: Arc<Self>, stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        // A transport without a peer pid: on unix that is an in-process pair; on the loopback
        // TCP transport the token check below admits the connection. Neither may change the
        // supervisor (supervisor_peer::refusal).
        #[cfg(unix)]
        let origin = crate::daemon::supervisor_peer::PeerOrigin::Unknown;
        #[cfg(not(unix))]
        let origin = crate::daemon::supervisor_peer::PeerOrigin::TokenAuthenticated;
        // Box::pin keeps the request-loop future out of callers' layout (rustc query depth in test/example crates).
        Box::pin(self.handle_client_with_origin(stream, origin)).await
    }

    /// Serves one owner-socket connection whose peer pid the kernel reported, so supervisor
    /// mutations from a process inside a worker pane are refused (`supervisor_peer`).
    #[cfg(unix)]
    pub async fn handle_unix_client(self: Arc<Self>, stream: tokio::net::UnixStream) {
        use std::os::unix::io::AsRawFd;
        let pid = crate::daemon::supervisor_peer::peer_pid(stream.as_raw_fd());
        // The pid is bound to its process start time now, so a reused pid is noticed later.
        let origin = ferryx_foundation::task::spawn_blocking(move || {
            crate::daemon::supervisor_peer::identify(pid)
        })
        .await
        .unwrap_or(crate::daemon::supervisor_peer::PeerOrigin::Unknown);
        // Box::pin keeps the request-loop future out of callers' layout (rustc query depth in test/example crates).
        Box::pin(self.handle_client_with_origin(stream, origin)).await
    }

    /// Serves one loopback connection whose owning process the kernel's TCP table names, so the
    /// desktop app may change the supervisor and a pane process may not (`supervisor_peer_win`).
    /// An owner that cannot be resolved stays `TokenAuthenticated`, refused as before.
    #[cfg(windows)]
    pub async fn handle_tcp_client(self: Arc<Self>, stream: tokio::net::TcpStream) {
        let addresses = stream.peer_addr().ok().zip(stream.local_addr().ok());
        let origin = match addresses {
            Some((peer, listening)) => ferryx_foundation::task::spawn_blocking(move || {
                crate::daemon::supervisor_peer_win::sys::identify(peer, listening)
            })
            .await
            .unwrap_or(crate::daemon::supervisor_peer::PeerOrigin::TokenAuthenticated),
            None => crate::daemon::supervisor_peer::PeerOrigin::TokenAuthenticated,
        };
        // Box::pin keeps the request-loop future out of callers' layout (rustc query depth in test/example crates).
        Box::pin(self.handle_client_with_origin(stream, origin)).await
    }

    /// Why this connection's peer may not change the supervisor, or `None`. The process-table
    /// reads run on a blocking thread, never on a Tokio worker.
    pub async fn supervisor_peer_refusal(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
    ) -> Option<String> {
        use crate::daemon::supervisor_peer::PeerOrigin;
        if matches!(origin, PeerOrigin::TokenAuthenticated | PeerOrigin::Unknown) {
            return crate::daemon::supervisor_peer::refusal(
                origin,
                &crate::daemon::supervisor_peer::PaneSet::default(),
                &crate::daemon::supervisor_peer::SystemProcs,
            );
        }
        let pane_pids: Vec<u32> = self
            .terminal_service
            .list_sessions()
            .into_iter()
            .filter_map(|id| self.terminal_service.get_session(&id)?.pid())
            .collect();
        #[cfg(feature = "test-support")]
        let pane_pids: Vec<u32> = pane_pids
            .into_iter()
            .chain(self.test_pane_pids.lock().iter().copied())
            .collect();
        self.peer_refusal_among(origin, pane_pids).await
    }

    /// Whether the peer process runs in this session's own pane.
    pub(super) async fn peer_is_in_pane(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        session_id: &str,
    ) -> bool {
        if !matches!(
            origin,
            crate::daemon::supervisor_peer::PeerOrigin::Process(_)
        ) {
            return false;
        }
        let Some(pid) = self
            .terminal_service
            .get_session(session_id)
            .and_then(|session| session.pid())
        else {
            return false;
        };
        self.peer_refusal_among(origin, vec![pid]).await.is_some()
    }

    async fn peer_refusal_among(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        pane_pids: Vec<u32>,
    ) -> Option<String> {
        ferryx_foundation::task::spawn_blocking(move || {
            #[cfg(windows)]
            {
                let Some(table) = crate::daemon::supervisor_peer_win::sys::SystemWinProcs::snapshot() else {
                    return Some("the process table could not be read; this connection may not change the supervisor".into());
                };
                let panes = crate::daemon::supervisor_peer::PaneSet::of(pane_pids, &table);
                crate::daemon::supervisor_peer_win::classify(origin, &panes, &table)
            }
            #[cfg(not(windows))]
            {
                let table = crate::daemon::supervisor_peer::SystemProcs;
                let panes = crate::daemon::supervisor_peer::PaneSet::of(pane_pids, &table);
                crate::daemon::supervisor_peer::refusal(origin, &panes, &table)
            }
        })
        .await
        .unwrap_or_else(|error| Some(format!("the peer check failed: {error}")))
    }

    /// The vault's view of this daemon's panes, for the agent surface and the control socket.
    pub(super) fn vault_gate(&self) -> crate::daemon::vault_gate::DaemonVaultGate {
        crate::daemon::vault_gate::DaemonVaultGate {
            terminal_service: Arc::clone(&self.terminal_service),
            session_metadata: Arc::clone(&self.session_service.session_metadata),
            launch_profiles: self.session_service.launch_profile_store(),
            barred_spawns: self.vault.barred_spawns(),
        }
    }

    /// Whether the process behind this connection is served only what a vault-off pane may have:
    /// there is positive evidence that it came from a vault-off pane (it runs in or below one, or
    /// it carries the mark of one it left; [`DaemonVaultGate::standing`]). A process the daemon
    /// cannot place is not one, and neither is a peer it cannot identify: paired and relay frames
    /// have no local process.
    ///
    /// [`DaemonVaultGate::standing`]: crate::daemon::vault_gate::DaemonVaultGate::standing
    pub(super) async fn peer_is_vault_barred(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
    ) -> bool {
        use crate::daemon::supervisor_peer::PeerOrigin;
        if !matches!(origin, PeerOrigin::Process(_)) {
            return false;
        }
        let gate = self.vault_gate();
        ferryx_foundation::task::spawn_blocking(move || {
            gate.standing(origin, None) == ferryx_vault::peer_gate::PeerStanding::Barred
        })
        .await
        .unwrap_or(false)
    }

    /// Raw daemon frames admitted over a paired/relay connection must never acquire
    /// the owner socket's tunnel capability, even when the daemon also serves UDS.
    pub async fn handle_paired_client<S>(self: Arc<Self>, stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        // Box::pin keeps the request-loop future out of callers' layout (rustc query depth in test/example crates).
        crate::hub_runtime::with_admission(Box::pin(self.handle_client_on_transport(
            stream,
            crate::daemon::supervisor_peer::PeerOrigin::Unknown,
            ConnectionTransport::Paired,
        )))
        .await;
    }

    pub async fn handle_client_with_origin<S>(
        self: &Arc<Self>,
        stream: S,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        crate::hub_runtime::with_admission(Box::pin(self.handle_client_on_transport(
            stream,
            origin,
            ConnectionTransport::Local,
        )))
        .await;
    }
}
