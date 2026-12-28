#[path = "legacy_peer_liveness.rs"]
mod legacy_peer_liveness;
#[path = "machine_peer.rs"]
mod machine_peer;
use crate::daemon::agent_state::{
    wire_identity, AgentState, AgentStateHub, AgentStateSubscription,
};
use crate::daemon::client::read_transport_token;
use crate::daemon::manifest::{get_manifest_path, HandoverManifest};
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, DaemonSessionDetails, DaemonStreamMessage,
    DAEMON_PROTOCOL_VERSION,
};
use crate::remote::backend::{OutcomeAckError, RemoteSessionBackend, RemoteSessionDetails};
use crate::terminal::{
    AttachmentSnapshot, OutputChunk, PtySessionState, SessionAttachment, TerminalService,
    TerminalSignal,
};
use futures_util::future::BoxFuture;
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::TcpStream as LegacyStream;
#[cfg(unix)]
use tokio::net::UnixStream as LegacyStream;
use tokio::sync::broadcast;

/// The predecessors a daemon routes sessions to. [`TerminalService`] owns the list and the
/// [`SessionRouter`] built over it shares it, so a pane ending in the terminal layer can drop its
/// stale route without a handle on the router.
pub(crate) type LegacyRoutes = Arc<RwLock<Vec<Arc<LegacyPeer>>>>;

/// Drops an ended pane's id from every predecessor confirmed dead that still routes it.
///
/// A pane inherited from a predecessor stays on that predecessor's route after it exits here, so
/// [`SessionRouter::find_legacy_peer_for_session`] would send the id to a dead socket and the
/// listing could never drop the dead peer, whose ids must all be served here first. A live
/// predecessor is left alone: its own listing is the authority on what it routes.
#[cfg(unix)]
pub(crate) async fn forget_ended_session_route(routes: &LegacyRoutes, session_id: &str) {
    let peers = routes.read().clone();
    for peer in peers {
        if !peer.contains_session(session_id) || !peer.confirmed_dead().await {
            continue;
        }
        peer.remove_session(session_id);
        if let Err(error) = peer.persist_sessions().await {
            tracing::warn!(session_id, %error, "An exited pane left a dead predecessor's route but the route could not be persisted");
        }
    }
}

#[derive(Debug, Clone)]
pub struct LegacyPeer {
    socket_path: PathBuf,
    known_sessions: Arc<RwLock<Vec<String>>>,
    protocol_version: Arc<RwLock<u32>>,
    manifest_path: Option<PathBuf>,
    /// One predecessor attach per session, shared by every recovery reader. See
    /// [`LegacyPeer::recovery_subscription`].
    recovery_feeds:
        Arc<parking_lot::Mutex<std::collections::HashMap<String, std::sync::Weak<RecoveryFeed>>>>,
    /// Set once the predecessor is proven gone (`confirmed_dead`); a dead peer is never dialled again.
    dead: Arc<std::sync::atomic::AtomicBool>,
    /// Backoff and warning rate limit for session listings that fail.
    listing: Arc<parking_lot::Mutex<legacy_peer_liveness::ListingHealth>>,
}

type RecoveryFeed =
    tokio::sync::watch::Sender<Option<crate::remote::backend::RemoteRecoveryStatus>>;

#[cfg(unix)]
type LegacyReadHalf = tokio::net::unix::OwnedReadHalf;
#[cfg(unix)]
type LegacyWriteHalf = tokio::net::unix::OwnedWriteHalf;
#[cfg(not(unix))]
type LegacyReadHalf = tokio::net::tcp::OwnedReadHalf;
#[cfg(not(unix))]
type LegacyWriteHalf = tokio::net::tcp::OwnedWriteHalf;

/// Whether an SSH transport state still owns a live target, for the `running` flag this router
/// projects. Mirrors daemon admission (`session_service::ssh_transport_is_live`): `Reconnecting`
/// is the same target between redials, so a projection that called it not running would leave a
/// restored session looking exited until its first redial succeeds.
fn ssh_projection_running(state: crate::terminal::remote::RemoteConnectionState) -> bool {
    matches!(
        state,
        crate::terminal::remote::RemoteConnectionState::Connected
            | crate::terminal::remote::RemoteConnectionState::Reconnecting
    )
}

impl LegacyPeer {
    pub fn new(socket_path: PathBuf, initial_sessions: Vec<String>) -> Self {
        Self {
            socket_path,
            known_sessions: Arc::new(RwLock::new(initial_sessions)),
            protocol_version: Arc::new(RwLock::new(DAEMON_PROTOCOL_VERSION)),
            manifest_path: None,
            recovery_feeds: Arc::default(),
            dead: Arc::default(),
            listing: Arc::default(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn contains_session(&self, session_id: &str) -> bool {
        self.known_sessions.read().iter().any(|s| s == session_id)
    }

    pub fn session_ids(&self) -> Vec<String> {
        self.known_sessions.read().clone()
    }

    pub fn remove_session(&self, session_id: &str) {
        self.known_sessions.write().retain(|s| s != session_id);
    }

    #[cfg(unix)]
    async fn connect_stream(&self) -> Result<LegacyStream, String> {
        let socket_path = self.socket_path.clone();
        ferryx_foundation::task::spawn_blocking(move || {
            crate::daemon::server::validate_runtime_socket_path(&socket_path)
        })
        .await
        .map_err(|e| format!("Validation task failed: {e}"))??;

        LegacyStream::connect(&self.socket_path).await.map_err(|e| {
            format!(
                "Failed to connect to legacy daemon at {}: {e}",
                self.socket_path.display()
            )
        })
    }

    #[cfg(not(unix))]
    async fn connect_stream(&self) -> Result<LegacyStream, String> {
        let port_str = std::fs::read_to_string(&self.socket_path)
            .map_err(|e| format!("Failed to read legacy daemon port file: {e}"))?;
        let port: u16 = port_str
            .trim()
            .parse()
            .map_err(|e| format!("Invalid legacy daemon port: {e}"))?;
        LegacyStream::connect(format!("127.0.0.1:{port}"))
            .await
            .map_err(|e| format!("Failed to connect to legacy daemon: {e}"))
    }

    async fn connect_and_handshake(
        &self,
    ) -> Result<(BufReader<LegacyReadHalf>, LegacyWriteHalf), String> {
        let stream = self.connect_stream().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let ver = *self.protocol_version.read();
        let hs = DaemonRequest::Handshake {
            version: ver,
            token: read_transport_token(),
        };
        let mut hs_json = serde_json::to_string(&hs).map_err(|e| e.to_string())?;
        hs_json.push('\n');
        write_half
            .write_all(hs_json.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;

        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .map_err(|_| "Legacy handshake timed out".to_string())?
            .map_err(|e| format!("Legacy handshake read failed: {e}"))?;

        let hs_resp: DaemonResponse =
            serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
        match hs_resp {
            DaemonResponse::HandshakeOk { .. } => Ok((reader, write_half)),
            DaemonResponse::ProtocolMismatch {
                expected_version, ..
            } => {
                // The legacy daemon is running an older protocol version and closed the connection.
                // Reconnect with a fresh socket stream and send the handshake with expected_version.
                *self.protocol_version.write() = expected_version;
                drop(reader);
                drop(write_half);

                let stream = self.connect_stream().await?;
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);

                let retry_hs = DaemonRequest::Handshake {
                    version: expected_version,
                    token: read_transport_token(),
                };
                let mut retry_json = serde_json::to_string(&retry_hs).map_err(|e| e.to_string())?;
                retry_json.push('\n');
                write_half
                    .write_all(retry_json.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                write_half.flush().await.map_err(|e| e.to_string())?;

                line.clear();
                tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
                    .await
                    .map_err(|_| "Legacy handshake retry timed out".to_string())?
                    .map_err(|e| format!("Legacy handshake retry read failed: {e}"))?;

                let retry_resp: DaemonResponse =
                    serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
                match retry_resp {
                    DaemonResponse::HandshakeOk { .. } => Ok((reader, write_half)),
                    other => Err(format!(
                        "Unexpected handshake retry response from legacy daemon: {other:?}"
                    )),
                }
            }
            other => Err(format!(
                "Unexpected handshake from legacy daemon: {other:?}"
            )),
        }
    }

    pub async fn send_request(&self, req: &DaemonRequest) -> Result<DaemonResponse, String> {
        let (mut reader, mut write_half) = self.connect_and_handshake().await?;

        let mut line = String::new();
        let mut req_json = serde_json::to_string(req).map_err(|e| e.to_string())?;
        req_json.push('\n');
        write_half
            .write_all(req_json.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;

        line.clear();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .map_err(|_| "Legacy request timed out".to_string())?
            .map_err(|e| format!("Legacy response read failed: {e}"))?;

        if line.trim().is_empty() {
            return Err("Legacy daemon closed connection without response".to_string());
        }

        let response: DaemonResponse = serde_json::from_str(line.trim())
            .map_err(|e| format!("Failed to parse legacy response: {e}"))?;
        if self.forget_explicitly_missing_session(req, &response) {
            self.persist_sessions().await?;
        }
        Ok(response)
    }

    fn forget_explicitly_missing_session(
        &self,
        req: &DaemonRequest,
        response: &DaemonResponse,
    ) -> bool {
        let queried_id = match req {
            DaemonRequest::RemoteSessionDetails { session_id }
            | DaemonRequest::DescribeSession { session_id } => session_id,
            _ => return false,
        };
        // Missing remote-runtime metadata also describes a live local PTY.
        // Only an explicit absence response proves that its legacy route is stale.
        if matches!(response, DaemonResponse::Error { code, .. }
            if code.as_deref() == Some("SESSION_NOT_FOUND"))
        {
            self.remove_session(queried_id);
            true
        } else {
            false
        }
    }

    pub(crate) async fn persist_sessions(&self) -> Result<(), String> {
        let Some(path) = self.manifest_path.clone() else {
            return Ok(());
        };
        let socket = self.socket_path.clone();
        let sessions = self.known_sessions.read().clone();
        ferryx_foundation::blocking::run_blocking(move || {
            HandoverManifest::update_at_path(&path, |manifest| {
                if let Some(route) = manifest
                    .routes
                    .iter_mut()
                    .find(|route| route.legacy_socket_path == socket)
                {
                    route.sessions.retain(|id| sessions.contains(id));
                }
                manifest.routes.retain(|route| !route.sessions.is_empty());
            })
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())
    }

    pub async fn list_sessions(&self) -> Result<Vec<String>, String> {
        match self.send_request(&DaemonRequest::ListSessions).await? {
            DaemonResponse::ListSessionsOk { sessions, .. } => {
                let changed = {
                    let known = self.known_sessions.read();
                    known.iter().collect::<std::collections::HashSet<_>>()
                        != sessions.iter().collect::<std::collections::HashSet<_>>()
                };
                *self.known_sessions.write() = sessions.clone();
                if changed {
                    if let Err(error) = self.persist_sessions().await {
                        // Inventory succeeded: a maintenance write cannot disprove
                        // predecessor ownership or permit a competing controller.
                        tracing::warn!(%error, legacy_socket = %self.socket_path.display(),
                            "Failed to persist reachable legacy daemon inventory");
                    }
                }
                Ok(sessions)
            }
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for ListSessions: {other:?}")),
        }
    }

    pub async fn describe_session(&self, session_id: &str) -> Result<DaemonSessionDetails, String> {
        match self
            .send_request(&DaemonRequest::DescribeSession {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!(
                "Unexpected response for DescribeSession: {other:?}"
            )),
        }
    }

    pub async fn describe_session_identity(
        &self,
        session_id: &str,
    ) -> Result<(DaemonSessionDetails, Option<String>), String> {
        match self
            .send_request(&DaemonRequest::DescribeSession {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::DescribeSessionOk {
                session,
                daemon_epoch,
            } => Ok((session, daemon_epoch)),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!(
                "Unexpected identity description response: {other:?}"
            )),
        }
    }

    pub async fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), String> {
        match self
            .send_request(&DaemonRequest::Write {
                session_id: session_id.to_string(),
                data: data.to_vec(),
                expected_conversation_id: None,
            })
            .await?
        {
            DaemonResponse::WriteOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for Write: {other:?}")),
        }
    }

    pub async fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        match self
            .send_request(&DaemonRequest::Resize {
                session_id: session_id.to_string(),
                cols,
                rows,
            })
            .await?
        {
            DaemonResponse::ResizeOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for Resize: {other:?}")),
        }
    }

    pub async fn signal(&self, session_id: &str, signal: TerminalSignal) -> Result<(), String> {
        match self
            .send_request(&DaemonRequest::Signal {
                session_id: session_id.to_string(),
                signal,
            })
            .await?
        {
            DaemonResponse::SignalOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for Signal: {other:?}")),
        }
    }

    pub async fn close(&self, session_id: &str) -> Result<(), String> {
        let resp = self
            .send_request(&DaemonRequest::Close {
                session_id: session_id.to_string(),
            })
            .await?;
        self.remove_session(session_id);
        match resp {
            DaemonResponse::CloseOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for Close: {other:?}")),
        }
    }

    pub async fn discover_agent_session(
        &self,
        session_id: &str,
        agent_type: &str,
    ) -> Result<Option<String>, String> {
        match self
            .send_request(&DaemonRequest::DiscoverAgentSession {
                session_id: session_id.to_string(),
                agent_type: agent_type.to_string(),
            })
            .await?
        {
            DaemonResponse::DiscoverAgentSessionOk {
                provider_session_id,
            } => Ok(provider_session_id),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!(
                "Unexpected response for DiscoverAgentSession: {other:?}"
            )),
        }
    }

    pub async fn reset_agent_state(&self, session_id: &str) -> Result<(), String> {
        match self
            .send_request(&DaemonRequest::ResetAgentState {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::ResetAgentStateOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!(
                "Unexpected response for ResetAgentState: {other:?}"
            )),
        }
    }

    pub(crate) async fn attach_and_stream<W, R>(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        client_writer: &mut W,
        client_reader: &mut R,
        mut agent_states: AgentStateSubscription,
        agent_state_hub: Arc<AgentStateHub>,
    ) -> Result<(), String>
    where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let (mut reader, mut write_half) = self.connect_and_handshake().await?;
        // Counted only once the predecessor answered: a failed connect is not a stream attach.
        crate::daemon::perf_counters::note_legacy_attach_stream(session_id);

        let mut line = String::new();
        let attach_req = DaemonRequest::Attach {
            session_id: session_id.to_string(),
            after_sequence,
            control_only: false,
            binary_output: false,
            handles_vt_queries: false,
            history_as_segments: false,
        };
        let mut req_json = serde_json::to_string(&attach_req).map_err(|e| e.to_string())?;
        req_json.push('\n');
        write_half
            .write_all(req_json.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;

        line.clear();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("Legacy attach response read failed: {e}"))?;
        if line.trim().is_empty() {
            return Err("Legacy daemon closed connection on attach".to_string());
        }

        // Forward AttachOk frame directly to client writer
        client_writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        client_writer.flush().await.map_err(|e| e.to_string())?;

        if let Some(snapshot) = agent_states.snapshot.as_ref() {
            let (provider_session, state_source) =
                wire_identity(snapshot, agent_states.snapshot_launch_argv);
            let message = DaemonStreamMessage::AgentState {
                session_id: snapshot.session_id.as_str().into(),
                state: snapshot.state.as_str().into(),
                agent: snapshot.agent.as_deref().map(Into::into),
                provider_session,
                detail: snapshot.detail.as_deref().map(Into::into),
                is_snapshot: true,
                origin: snapshot.origin,
                state_source,
                outcome: snapshot.outcome,
                kind: snapshot.kind,
                last_action: agent_states.snapshot_last_action.as_deref().map(Into::into),
            };
            let frame = crate::daemon::protocol::encode_daemon_stream_frame(&message)
                .map_err(|error| error.to_string())?;
            client_writer
                .write_all(frame.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            client_writer
                .flush()
                .await
                .map_err(|error| error.to_string())?;
        }

        let mut client_disconnect_buf = [0u8; 1];
        let mut remote_status = crate::terminal::remote_status_key::RemoteStatusDedup::default();
        let mut lines = reader.lines();
        loop {
            tokio::select! {
                biased;
                disconnect = client_reader.read(&mut client_disconnect_buf) => {
                    match disconnect {
                        Ok(0) | Err(_) => {
                            tracing::debug!(session_id, "Client disconnected from proxy attach stream");
                        }
                        Ok(_) => {
                            tracing::debug!(session_id, "Unexpected client data on proxy attach stream");
                        }
                    }
                    break;
                }
                // Drain a report produced by the previous predecessor frame before reading the
                // next frame (especially Exit), preserving fast working -> idle transitions.
                report = agent_states.receiver.recv() => match report {
                    Ok(report) if report.state.session_id == session_id => {
                        let (provider_session, state_source) =
                            wire_identity(&report.state, report.launch_argv);
                        let message = DaemonStreamMessage::AgentState {
                            session_id: report.state.session_id.as_str().into(),
                            state: report.state.state.as_str().into(),
                            agent: report.state.agent.as_deref().map(Into::into),
                            provider_session,
                            detail: report.state.detail.as_deref().map(Into::into),
                            is_snapshot: report.is_snapshot,
                            origin: report.state.origin,
                            state_source,
                            outcome: report.state.outcome,
                            kind: report.state.kind,
                            last_action: report.last_action.as_deref().map(Into::into),
                        };
                        let frame = crate::daemon::protocol::encode_daemon_stream_frame(&message)
                            .map_err(|error| error.to_string())?;
                        client_writer.write_all(frame.as_bytes()).await.map_err(|error| error.to_string())?;
                        client_writer.flush().await.map_err(|error| error.to_string())?;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(current) = agent_states.resynchronize(session_id) {
                            let (provider_session, state_source) =
                                wire_identity(&current, agent_states.snapshot_launch_argv);
                            let message = DaemonStreamMessage::AgentState {
                                session_id: current.session_id.as_str().into(), state: current.state.as_str().into(),
                                agent: current.agent.as_deref().map(Into::into), provider_session,
                                detail: current.detail.as_deref().map(Into::into),
                                is_snapshot: true,
                                origin: current.origin,
                                state_source,
                                outcome: current.outcome,
                                kind: current.kind,
                                last_action: agent_states.snapshot_last_action.as_deref().map(Into::into),
                            };
                            let frame = crate::daemon::protocol::encode_daemon_stream_frame(&message)
                                .map_err(|error| error.to_string())?;
                            client_writer.write_all(frame.as_bytes()).await.map_err(|error| error.to_string())?;
                            client_writer.flush().await.map_err(|error| error.to_string())?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                read = lines.next_line() => {
                    let Some(mut line) = read.map_err(|error| error.to_string())? else { break; };
                    line.push('\n');
                    match serde_json::from_str::<DaemonStreamMessage<'_>>(line.trim()) {
                        Ok(DaemonStreamMessage::AgentState { session_id, state, agent, provider_session, detail, is_snapshot, origin, state_source, outcome, kind, last_action }) => {
                            // The predecessor's frame names the newest action it holds for the
                            // session (a snapshot included), so it is kept as the current one.
                            agent_state_hub.note_last_action(&session_id, last_action.map(|value| value.into_owned()));
                            let launch_argv = state_source == Some(crate::daemon::protocol::AgentStateWireSource::LaunchArgv);
                            agent_state_hub.note_launch_argv(&session_id, provider_session.as_ref().filter(|_| launch_argv));
                            agent_state_hub.publish_legacy(AgentState {
                                session_id: session_id.into_owned(), state: state.into_owned(),
                                agent: agent.map(|value| value.into_owned()), provider_session,
                                detail: detail.map(|value| value.into_owned()),
                                origin: crate::daemon::protocol::AgentStateOrigin::from_wire(origin, state_source),
                                outcome,
                                kind,
                            }, is_snapshot);
                        }
                        Ok(DaemonStreamMessage::RemoteStatus { state, generation, failure, replay_gap, descriptor, .. }) => {
                            // A predecessor re-sends its status with every output read; only a
                            // change reaches the client.
                            let key = crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                                &state, generation, &failure, &replay_gap, &descriptor,
                            );
                            if remote_status.should_emit(session_id, key) {
                                crate::daemon::perf_counters::increment(crate::daemon::perf_counters::Counter::LegacyStatusForwarded);
                                client_writer.write_all(line.as_bytes()).await.map_err(|error| error.to_string())?;
                                client_writer.flush().await.map_err(|error| error.to_string())?;
                            } else {
                                crate::daemon::perf_counters::increment(crate::daemon::perf_counters::Counter::LegacyStatusSuppressed);
                            }
                        }
                        Ok(DaemonStreamMessage::Exit { .. }) => {
                            agent_state_hub.remove(session_id);
                            client_writer.write_all(line.as_bytes()).await.map_err(|error| error.to_string())?;
                            client_writer.flush().await.map_err(|error| error.to_string())?;
                            break;
                        }
                        _ => {
                            client_writer.write_all(line.as_bytes()).await.map_err(|error| error.to_string())?;
                            client_writer.flush().await.map_err(|error| error.to_string())?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// The history a legacy attach returns, without a relay: the connection is dropped as soon
    /// as `AttachOk` is parsed, so the predecessor streams nothing and no task outlives the call.
    pub async fn attach_snapshot(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<AttachmentSnapshot, String> {
        let (snapshot, _, _) = self.request_attach(session_id, after_sequence).await?;
        Ok(snapshot)
    }

    pub async fn attach_session(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<SessionAttachment, String> {
        let (snapshot, mut reader, write_half) =
            self.request_attach(session_id, after_sequence).await?;
        let (tx, rx) = broadcast::channel(2048);

        ferryx_foundation::task::spawn(async move {
            let _keepalive = write_half;
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 || tx.receiver_count() == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<DaemonStreamMessage<'_>>(trimmed) {
                    match msg {
                        DaemonStreamMessage::Output {
                            sequence,
                            data,
                            metrics_read_unix_micros,
                            ..
                        } => {
                            if tx
                                .send(OutputChunk {
                                    sequence,
                                    bytes: data,
                                    metrics_read_unix_micros,
                                    replay_gap: None,
                                })
                                .is_err()
                                || tx.receiver_count() == 0
                            {
                                break;
                            }
                        }
                        DaemonStreamMessage::Gap {
                            requested_after_sequence,
                            available_from_sequence,
                            ..
                        } => {
                            if tx
                                .send(OutputChunk {
                                    sequence: available_from_sequence.saturating_sub(1),
                                    bytes: Vec::new().into(),
                                    metrics_read_unix_micros: None,
                                    replay_gap: Some(crate::terminal::output_hub::ReplayGap {
                                        requested_after_sequence,
                                        available_from_sequence,
                                    }),
                                })
                                .is_err()
                                || tx.receiver_count() == 0
                            {
                                break;
                            }
                        }
                        DaemonStreamMessage::Exit { .. } => {
                            break;
                        }
                        _ => {}
                    }
                }
                if tx.receiver_count() == 0 {
                    break;
                }
                line.clear();
            }
        });

        Ok(SessionAttachment {
            snapshot,
            receiver: rx,
        })
    }

    /// Sends `Attach` on a fresh connection and parses `AttachOk`; the caller decides whether the
    /// connection lives on as a relay or is dropped.
    async fn request_attach(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<
        (
            AttachmentSnapshot,
            BufReader<LegacyReadHalf>,
            LegacyWriteHalf,
        ),
        String,
    > {
        let (mut reader, mut write_half) = self.connect_and_handshake().await?;

        let mut line = String::new();
        let attach_req = DaemonRequest::Attach {
            session_id: session_id.to_string(),
            after_sequence,
            control_only: false,
            binary_output: false,
            handles_vt_queries: false,
            history_as_segments: false,
        };
        let mut req_json = serde_json::to_string(&attach_req).map_err(|e| e.to_string())?;
        req_json.push('\n');
        write_half
            .write_all(req_json.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;

        line.clear();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("Legacy attach response read failed: {e}"))?;
        if line.trim().is_empty() {
            return Err("Legacy daemon closed connection on attach".to_string());
        }

        let attach_resp: DaemonResponse =
            serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
        match attach_resp {
            DaemonResponse::AttachOk {
                start_sequence,
                end_sequence,
                gap,
                history,
                history_segments,
                ..
            } => {
                crate::daemon::perf_counters::note_legacy_attach_snapshot(
                    session_id,
                    history.len()
                        + history_segments
                            .iter()
                            .map(|segment| segment.bytes.len())
                            .sum::<usize>(),
                );
                let segments = history_segments
                    .into_iter()
                    .map(|seg| crate::terminal::output_hub::HistorySegment {
                        cols: seg.cols,
                        rows: seg.rows,
                        bytes: seg.bytes.to_vec(),
                    })
                    .collect();
                let snapshot = AttachmentSnapshot {
                    session_id: session_id.to_string(),
                    history: history.to_vec(),
                    history_segments: segments,
                    history_start_sequence: start_sequence,
                    history_end_sequence: end_sequence,
                    gap,
                    history_incomplete: false,
                };
                Ok((snapshot, reader, write_half))
            }
            DaemonResponse::Error { message, .. } => Err(message),
            other => Err(format!("Unexpected response for Attach: {other:?}")),
        }
    }

    async fn recovery(
        &self,
        id: &str,
    ) -> Result<Option<crate::remote::backend::RecoveryStream>, String> {
        let details = match self
            .send_request(&DaemonRequest::RemoteSessionDetails {
                session_id: id.into(),
            })
            .await?
        {
            DaemonResponse::RemoteSessionDetailsOk { details, .. } => details,
            // A pre-recovery daemon cannot own a preserved SSH target. Do not
            // fall back on arbitrary errors: fail closed when classification fails.
            _ => return Err("Remote recovery status unavailable".into()),
        };
        if details.is_none() {
            return Ok(None);
        }
        self.recovery_subscription(id).await.map(Some)
    }

    /// The recovery status of `id`, fed by a single attach to the predecessor that every caller
    /// shares.
    ///
    /// Each caller used to open its own attach connection and hold it for as long as its stream
    /// lived, so a caller that never dropped its stream (a gateway socket whose close was never
    /// observed) kept a descriptor open for good. Measured on 2026-12-13: a daemon accumulated
    /// ~10,800 such connections at ~90 a minute, passed OPEN_MAX, and every later process spawn
    /// (`ssh` included) failed with EBADF. Sharing one connection per session bounds the
    /// descriptors to the sessions still routed to a predecessor. The connection ends when the
    /// predecessor ends the stream or the last reader drops; the registry holds only a weak
    /// reference, so it never keeps a feed alive by itself.
    async fn recovery_subscription(
        &self,
        id: &str,
    ) -> Result<crate::remote::backend::RecoveryStream, String> {
        let shared = self
            .recovery_feeds
            .lock()
            .get(id)
            .and_then(std::sync::Weak::upgrade);
        let receiver = match shared {
            Some(feed) => feed.subscribe(),
            None => {
                let (mut reader, mut write) = self.connect_and_handshake().await?;
                let request = DaemonRequest::Attach {
                    session_id: id.into(),
                    after_sequence: None,
                    control_only: false,
                    binary_output: false,
                    handles_vt_queries: false,
                    history_as_segments: false,
                };
                let mut wire = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
                wire.push(b'\n');
                write.write_all(&wire).await.map_err(|e| e.to_string())?;
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                    .await
                    .map_err(|_| "Recovery attach timed out")?
                    .map_err(|e| e.to_string())?;
                let response: DaemonResponse =
                    serde_json::from_str(&line).map_err(|e| e.to_string())?;
                if !matches!(response, DaemonResponse::AttachOk { .. }) {
                    return Err("Recovery attach rejected".into());
                }
                let (feed, receiver) = tokio::sync::watch::channel(None);
                let feed = Arc::new(feed);
                let mut feeds = self.recovery_feeds.lock();
                feeds.retain(|_, feed| feed.strong_count() > 0);
                feeds.insert(id.to_owned(), Arc::downgrade(&feed));
                drop(feeds);
                // The attach stream supplies its own initial status, avoiding a stale independent
                // Describe snapshot racing the subscription. The task owns both halves, so the
                // predecessor subscription closes as soon as the task ends.
                ferryx_foundation::task::spawn(async move {
                    let _write = write;
                    loop {
                        let mut line = String::new();
                        tokio::select! {
                            _ = feed.closed() => return,
                            read = reader.read_line(&mut line) => match read {
                                Ok(0) | Err(_) => return,
                                Ok(_) => {}
                            },
                        }
                        match serde_json::from_str::<DaemonStreamMessage<'_>>(&line) {
                            Ok(DaemonStreamMessage::RemoteStatus {
                                state, generation, ..
                            }) => {
                                // A predecessor re-sends its status with every output read; only a
                                // new (state, generation) pair wakes the readers.
                                let status = crate::remote::backend::RemoteRecoveryStatus {
                                    state,
                                    generation,
                                };
                                let forwarded = feed.send_if_modified(|last| {
                                    if last.as_ref() == Some(&status) {
                                        return false;
                                    }
                                    *last = Some(status);
                                    true
                                });
                                crate::daemon::perf_counters::increment(if forwarded {
                                    crate::daemon::perf_counters::Counter::LegacyStatusForwarded
                                } else {
                                    crate::daemon::perf_counters::Counter::LegacyStatusSuppressed
                                });
                            }
                            Ok(DaemonStreamMessage::Exit { .. }) | Err(_) => return,
                            _ => {}
                        }
                    }
                });
                receiver
            }
        };
        Ok(Box::pin(futures_util::stream::unfold(
            (receiver, true),
            |(mut receiver, first)| async move {
                if !first && receiver.changed().await.is_err() {
                    return None;
                }
                let status = receiver.wait_for(Option::is_some).await.ok()?.clone()?;
                Some((status, (receiver, false)))
            },
        )))
    }
}

pub struct SessionRouter {
    terminal_service: Arc<TerminalService>,
    legacy_peers: LegacyRoutes,
    pub(crate) recovery_lock: tokio::sync::Mutex<()>,
    workspace_ids: RwLock<std::collections::HashMap<String, (String, Option<PathBuf>)>>,
}

impl SessionRouter {
    pub fn new(terminal_service: Arc<TerminalService>) -> Self {
        Self {
            legacy_peers: Arc::clone(terminal_service.legacy_routes()),
            terminal_service,
            recovery_lock: tokio::sync::Mutex::new(()),
            workspace_ids: RwLock::new(std::collections::HashMap::new()),
        }
    }

    pub fn register_workspace(
        &self,
        session_id: &str,
        workspace_id: &str,
        ssh_store: Option<PathBuf>,
    ) {
        self.workspace_ids
            .write()
            .insert(session_id.to_owned(), (workspace_id.to_owned(), ssh_store));
    }

    pub(crate) fn remove_workspace(&self, session_id: &str) {
        self.workspace_ids.write().remove(session_id);
    }

    /// The workspace a session was registered under. The machine layer needs this to
    /// describe sessions this daemon owns but did not create through the machine spawn
    /// path (GUI-created local terminals, restored PTYs), which have no stored metadata.
    pub(crate) fn workspace_for(&self, session_id: &str) -> Option<(String, Option<PathBuf>)> {
        self.workspace_ids.read().get(session_id).cloned()
    }

    async fn validate_ssh_workspace(&self, session_id: &str) -> Result<(), String> {
        let target = self.workspace_ids.read().get(session_id).cloned();
        if let Some((id, Some(path))) = target {
            ferryx_foundation::blocking::run_blocking(move || {
                crate::ssh::projects::resolve(&path, &id)
            })
            .await
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn add_legacy_peer(&self, peer: Arc<LegacyPeer>) {
        self.legacy_peers.write().push(peer);
    }

    /// Every predecessor this daemon still routes sessions to.
    pub(crate) fn legacy_peers(&self) -> Vec<Arc<LegacyPeer>> {
        self.legacy_peers.read().clone()
    }

    /// Stops routing to a predecessor that no longer holds any session: a retired generation, one
    /// proven dead whose last route was dropped, or one that exited after handing every session it
    /// routed to this daemon.
    pub(crate) fn remove_legacy_peer(&self, peer: &Arc<LegacyPeer>) {
        self.legacy_peers
            .write()
            .retain(|known| !Arc::ptr_eq(known, peer));
    }

    /// Drops `session_id` from the route of `peer`, a predecessor proven dead, persists the route,
    /// and stops routing to the peer once it routes nothing. The persist error is the caller's to
    /// report; the in-memory route is dropped either way.
    pub(crate) async fn forget_dead_route(
        &self,
        peer: &Arc<LegacyPeer>,
        session_id: &str,
    ) -> Result<(), String> {
        peer.remove_session(session_id);
        let persisted = peer.persist_sessions().await;
        if peer.session_ids().is_empty() {
            self.remove_legacy_peer(peer);
        }
        persisted
    }

    pub async fn adopt_routes_from_manifest(&self) -> Result<(), String> {
        self.adopt_routes_from_manifest_at(get_manifest_path())
            .await
    }

    /// adopt_routes_from_manifest for an explicit manifest (in-process fixtures).
    pub(crate) async fn adopt_routes_from_manifest_at(
        &self,
        manifest_path: PathBuf,
    ) -> Result<(), String> {
        let pruned_path = manifest_path.clone();
        if !manifest_path.exists() {
            return Ok(());
        }
        let manifest = ferryx_foundation::blocking::run_blocking(move || {
            HandoverManifest::update_at_path(&manifest_path, |manifest| {
                manifest.prune_dead_routes();
            })
            .map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "Failed to load handover routes: {error}"
                ))
            })
        })
        .await
        .map_err(|error| error.to_string())?;

        let mut unreachable_routes: Vec<PathBuf> = Vec::new();
        for route in manifest.routes {
            if self
                .legacy_peers
                .read()
                .iter()
                .any(|p| p.socket_path() == route.legacy_socket_path)
            {
                continue;
            }
            let mut peer =
                LegacyPeer::new(route.legacy_socket_path.clone(), route.sessions.clone());
            peer.manifest_path = Some(pruned_path.clone());
            let peer = Arc::new(peer);
            match peer.list_sessions().await {
                Ok(_) => {
                    self.legacy_peers.write().push(peer);
                }
                Err(error) => {
                    tracing::warn!(
                        legacy_socket = %route.legacy_socket_path.display(),
                        "Dropping unreachable legacy daemon route during handover adoption: {error}"
                    );
                    unreachable_routes.push(route.legacy_socket_path);
                }
            }
        }

        if !unreachable_routes.is_empty() {
            let manifest_path = pruned_path;
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                HandoverManifest::update_at_path(&manifest_path, |manifest| {
                    for path in &unreachable_routes {
                        manifest.remove_route(path);
                    }
                })
                .map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(format!(
                        "Failed to prune stale handover routes: {error}"
                    ))
                })
            })
            .await;
        }
        Ok(())
    }

    pub fn is_local_session(&self, session_id: &str) -> bool {
        self.terminal_service.get_session(session_id).is_some()
            || self.terminal_service.keeper_serves(session_id)
            || self.terminal_service.remote().contains(session_id)
            || (crate::terminal::paired_runtime::Runtime::owns(session_id)
                && self.find_legacy_peer_for_session(session_id).is_none())
    }

    /// A paired session id is served here unless an older generation that kept it across an
    /// upgrade (todo 8) still owns it and this daemon runs no actor for it.
    ///
    /// A session this daemon runs itself (a local PTY or a remote controller) is never routed to
    /// a peer: a predecessor's session list can outlive the predecessor, and routing a session
    /// this daemon owns to a dead peer socket fails every request for it.
    pub fn find_legacy_peer_for_session(&self, session_id: &str) -> Option<Arc<LegacyPeer>> {
        if self.serves_locally(session_id) {
            return None;
        }
        let peers = self.legacy_peers.read();
        peers
            .iter()
            .find(|p| p.contains_session(session_id))
            .cloned()
    }

    /// Whether this daemon runs `session_id` itself: a local PTY, a keeper pane, an SSH controller
    /// or a paired actor. Such a session is never routed to a predecessor.
    fn serves_locally(&self, session_id: &str) -> bool {
        self.terminal_service.get_session(session_id).is_some()
            || self.terminal_service.keeper_serves(session_id)
            || self.terminal_service.remote().contains(session_id)
            || (crate::terminal::paired_runtime::Runtime::owns(session_id)
                && self.terminal_service.paired().contains(session_id))
    }

    pub async fn list_sessions(&self) -> Vec<String> {
        let mut all_sessions = self.terminal_service.list_sessions();
        let peers = self.legacy_peers.read().clone();
        for peer in peers {
            for s in self.list_peer_sessions(&peer).await {
                if !all_sessions.contains(&s) {
                    all_sessions.push(s);
                }
            }
        }
        all_sessions
    }

    /// The sessions one predecessor contributes to a listing. Listings come from every client poll
    /// (`ListSessions`, `ListSessionSummaries`, the remote agent list), several per second, so a
    /// predecessor that cannot answer must cost nothing per call: a dead one is never dialled again,
    /// and an unreachable live one is asked again only after a growing pause, with its warning
    /// rate limited. Whenever the predecessor is not asked or does not answer, the ids it is known
    /// to route are listed from the route: those listings feed GUI restore reconciliation and
    /// orphan discard, so leaving a live predecessor's sessions out would close its panes.
    async fn list_peer_sessions(&self, peer: &Arc<LegacyPeer>) -> Vec<String> {
        if peer.is_dead() {
            return self.dead_peer_sessions(peer).await;
        }
        let now = std::time::Instant::now();
        if !peer.listing_due(now) {
            return peer.session_ids();
        }
        let error = match peer.list_sessions().await {
            Ok(sessions) => {
                if peer.listing_succeeded() {
                    tracing::info!(legacy_socket = %peer.socket_path().display(), "A legacy daemon lists its sessions again");
                }
                return sessions;
            }
            Err(error) => error,
        };
        if peer.confirmed_dead().await {
            tracing::info!(
                %error,
                legacy_socket = %peer.socket_path().display(),
                routed = peer.session_ids().len(),
                "A legacy daemon has exited; it is no longer asked for its sessions"
            );
            return self.dead_peer_sessions(peer).await;
        }
        if let Some(suppressed) = peer.listing_failed(now) {
            tracing::warn!(
                %error,
                suppressed,
                legacy_socket = %peer.socket_path().display(),
                "A legacy daemon did not list its sessions; its last known sessions are listed instead"
            );
        }
        peer.session_ids()
    }

    /// A dead predecessor's local terminals ended with it; its retained SSH and paired sessions
    /// survive in their records. The ids it still routes are listed from the route without any I/O,
    /// so the summary or attach that names one runs retained recovery, which restores the session
    /// or drops a route nothing can restore (`recover_retained_session_locked`). A dead peer that
    /// routes nothing is removed, with its handover route. One whose every routed session this
    /// daemon already serves itself (it exited after handing them all over) is dropped as well.
    async fn dead_peer_sessions(&self, peer: &Arc<LegacyPeer>) -> Vec<String> {
        let routed = peer.session_ids();
        if routed.is_empty() {
            self.remove_legacy_peer(peer);
            if let Err(error) = peer.persist_sessions().await {
                tracing::warn!(%error, legacy_socket = %peer.socket_path().display(),
                    "Stopped routing to an exited legacy daemon but could not prune its handover route");
            }
        } else if routed.iter().all(|id| self.serves_locally(id)) {
            self.remove_legacy_peer(peer);
            tracing::info!(
                legacy_socket = %peer.socket_path().display(),
                "Stopped routing to a predecessor that exited after handing over every session it routed"
            );
        }
        routed
    }
}

impl RemoteSessionBackend for SessionRouter {
    fn grid_hub(&self, id: &str) -> Option<Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        if self.find_legacy_peer_for_session(id).is_some() {
            return None;
        }
        self.terminal_service.grid_hub(id)
    }
    fn screen_hub(&self, id: &str) -> Option<Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        if self.find_legacy_peer_for_session(id).is_some() {
            return None;
        }
        self.terminal_service.screen_hub(id)
    }
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<(), OutcomeAckError>> {
        Box::pin(async move {
            self.validate_ssh_workspace(id)
                .await
                .map_err(OutcomeAckError::Unreachable)?;
            if self.is_local_session(id) {
                return self.terminal_service.acknowledge_agent_outcome(id).await;
            }
            let peer = self
                .find_legacy_peer_for_session(id)
                .ok_or(OutcomeAckError::UnknownSession)?;
            match peer
                .send_request(&DaemonRequest::AcknowledgeAgentOutcome {
                    session_id: id.into(),
                    expected_episode: None,
                })
                .await
                .map_err(OutcomeAckError::Unreachable)?
            {
                DaemonResponse::AcknowledgeAgentOutcomeOk => Ok(()),
                DaemonResponse::Error { message, code, .. } => {
                    Err(OutcomeAckError::from_daemon_code(code.as_deref(), message))
                }
                _ => Err(OutcomeAckError::Rejected("unexpected peer response".into())),
            }
        })
    }
    fn recovery<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<crate::remote::backend::RecoveryStream>, String>> {
        Box::pin(async move {
            self.validate_ssh_workspace(id).await?;
            if self.is_local_session(id) {
                return RemoteSessionBackend::recovery(self.terminal_service.as_ref(), id).await;
            }
            if let Some(peer) = self.find_legacy_peer_for_session(id) {
                return peer.recovery(id).await;
            }
            // "Session unavailable" is a wire code peers match on; the id goes to the log.
            tracing::info!(session_id = %id, "recovery requested for a session no local or peer daemon holds");
            Err("Session unavailable".into())
        })
    }
    fn write_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.validate_ssh_workspace(id).await?;
            if self.is_local_session(id) {
                return RemoteSessionBackend::write_generation(
                    self.terminal_service.as_ref(),
                    id,
                    generation,
                    data,
                )
                .await;
            }
            let peer = self
                .find_legacy_peer_for_session(id)
                .ok_or("Session unavailable")?;
            match peer
                .send_request(&DaemonRequest::RemoteWrite {
                    session_id: id.into(),
                    generation,
                    data: data.to_vec(),
                })
                .await?
            {
                DaemonResponse::WriteOk => Ok(()),
                _ => Err("Remote input rejected".into()),
            }
        })
    }
    fn resize_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.validate_ssh_workspace(id).await?;
            if self.is_local_session(id) {
                return RemoteSessionBackend::resize_generation(
                    self.terminal_service.as_ref(),
                    id,
                    generation,
                    cols,
                    rows,
                )
                .await;
            }
            let peer = self
                .find_legacy_peer_for_session(id)
                .ok_or("Session unavailable")?;
            match peer
                .send_request(&DaemonRequest::RemoteResize {
                    session_id: id.into(),
                    generation,
                    cols,
                    rows,
                })
                .await?
            {
                DaemonResponse::ResizeOk => Ok(()),
                _ => Err("Remote resize rejected".into()),
            }
        })
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move { SessionRouter::list_sessions(self).await })
    }

    fn describe_session(
        &self,
        session_id: &str,
    ) -> BoxFuture<'_, Result<RemoteSessionDetails, String>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.validate_ssh_workspace(&session_id).await?;
            if let Some(details) = self.terminal_service.remote().details(&session_id) {
                let hub_owned = self.terminal_service.output_hub().has_session(&session_id);
                return Ok(RemoteSessionDetails {
                    session_id,
                    workspace_id: Some(details.descriptor.config.project_id),
                    worktree_label: None,
                    worktree_path: Some(PathBuf::from(details.descriptor.config.project_path)),
                    // The projection must agree with admission: `Reconnecting` is the same
                    // target between redials (the helper keeps the session and its output),
                    // so reporting it as not running contradicts `ssh_transport_is_live`
                    // and makes a restored session look exited until its first redial lands.
                    running: ssh_projection_running(details.state),
                    cols: details.descriptor.cols,
                    rows: details.descriptor.rows,
                    hub_owned,
                });
            }
            if self.is_local_session(&session_id) {
                let session = self.terminal_service.get_session(&session_id);
                // A keeper-owned session has no `PtySession` here, so its size comes from the
                // keeper's record for the child rather than from a master this process does not
                // hold. Answering "not found" for one would contradict `is_local_session` above.
                let (cols, rows, running, worktree_path) = match session.as_ref() {
                    Some(session) => (
                        session.get_size().0,
                        session.get_size().1,
                        matches!(
                            session.state(),
                            PtySessionState::Running | PtySessionState::Starting
                        ),
                        session.worktree_path(),
                    ),
                    // Only the keeper is described this way. Any other id that reached this arm
                    // without a `PtySession` has nothing this daemon can vouch for, and keeping the
                    // old answer for it means this change alters nothing but keeper sessions.
                    None if self.terminal_service.keeper_serves(&session_id) => {
                        // Disk read (the keeper's durable table), so it goes through a blocking
                        // worker rather than stalling the runtime on a describe.
                        let service = Arc::clone(&self.terminal_service);
                        let lookup = session_id.clone();
                        let geometry = ferryx_foundation::blocking::run_blocking(move || {
                            Ok::<_, ferryx_foundation::ipc_error::IpcError>(
                                service.keeper_geometry(&lookup),
                            )
                        })
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or((80, 24));
                        // The keeper tracks neither a cwd nor a hibernated state for this daemon, and
                        // a session it holds is by construction live.
                        (geometry.0, geometry.1, true, None)
                    }
                    None => return Err(format!("Session '{session_id}' not found")),
                };
                let workspace_id = self
                    .workspace_ids
                    .read()
                    .get(&session_id)
                    .map(|(id, _)| id.clone());
                let hub_owned = self.terminal_service.output_hub().has_session(&session_id);
                Ok(RemoteSessionDetails {
                    session_id,
                    workspace_id,
                    worktree_label: None,
                    worktree_path,
                    running,
                    cols,
                    rows,
                    hub_owned,
                })
            } else if let Some(peer) = self.find_legacy_peer_for_session(&session_id) {
                let details = peer.describe_session(&session_id).await?;
                Ok(RemoteSessionDetails {
                    session_id: details.session_id,
                    workspace_id: details.workspace_id,
                    worktree_label: details.worktree.as_ref().map(|w| w.slug.clone()),
                    worktree_path: details.cwd.map(PathBuf::from),
                    running: details.running,
                    cols: details.cols,
                    rows: details.rows,
                    // A predecessor owns the session's hub, so its screen reads keep the
                    // attach/replay path.
                    hub_owned: false,
                })
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }

    fn paired_recovery_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<crate::remote::backend::RemotePairedRecoveryOutcome>, String>>
    {
        Box::pin(async move {
            let outcome = self.terminal_service.paired().recovery_outcome(session_id);
            Ok(outcome
                .filter(|outcome| {
                    outcome.backend_session_id == session_id
                        && !outcome.incarnation.is_empty()
                        && !outcome.daemon_epoch.is_empty()
                })
                .map(
                    |outcome| crate::remote::backend::RemotePairedRecoveryOutcome {
                        backend_session_id: outcome.backend_session_id,
                        daemon_epoch: outcome.daemon_epoch,
                        incarnation: outcome.incarnation,
                        generation: outcome.generation,
                        state: outcome.state,
                        blocked_reason: outcome.blocked_reason,
                        exit_code: outcome.exit_code,
                    },
                ))
        })
    }

    fn attach_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'_, Result<SessionAttachment, String>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.validate_ssh_workspace(&session_id).await?;
            if self.is_local_session(&session_id) {
                self.terminal_service
                    .attach_with_sequence(&session_id, after_sequence)
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self.find_legacy_peer_for_session(&session_id) {
                peer.attach_session(&session_id, after_sequence).await
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }

    fn snapshot_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<AttachmentSnapshot, String>> {
        Box::pin(async move {
            self.validate_ssh_workspace(session_id).await?;
            if self.is_local_session(session_id) {
                self.terminal_service
                    .attach_with_sequence(session_id, after_sequence)
                    .map(|attachment| attachment.snapshot)
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self.find_legacy_peer_for_session(session_id) {
                peer.attach_snapshot(session_id, after_sequence).await
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }

    fn write_input(&self, session_id: &str, data: &[u8]) -> BoxFuture<'_, Result<(), String>> {
        let session_id = session_id.to_string();
        let data = data.to_vec();
        Box::pin(async move {
            self.validate_ssh_workspace(&session_id).await?;
            if self.is_local_session(&session_id) {
                let generation = self
                    .terminal_service
                    .remote()
                    .details(&session_id)
                    .map(|d| d.generation)
                    .unwrap_or(0);
                self.terminal_service
                    .write_input_operation(&session_id, generation, data)
                    .map_err(|e| e.to_string())?
                    .await
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self.find_legacy_peer_for_session(&session_id) {
                peer.write_input(&session_id, &data).await
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }

    fn resize(&self, session_id: &str, cols: u16, rows: u16) -> BoxFuture<'_, Result<(), String>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.validate_ssh_workspace(&session_id).await?;
            if self.is_local_session(&session_id) {
                let generation = self
                    .terminal_service
                    .remote()
                    .details(&session_id)
                    .map(|d| d.generation)
                    .unwrap_or(0);
                self.terminal_service
                    .resize_operation(&session_id, generation, cols, rows)
                    .map_err(|e| e.to_string())?
                    .await
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self.find_legacy_peer_for_session(&session_id) {
                peer.resize(&session_id, cols, rows).await
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }

    fn signal(
        &self,
        session_id: &str,
        signal: TerminalSignal,
    ) -> BoxFuture<'_, Result<(), String>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.validate_ssh_workspace(&session_id).await?;
            if self.is_local_session(&session_id) {
                self.terminal_service
                    .signal(&session_id, signal)
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self.find_legacy_peer_for_session(&session_id) {
                peer.signal(&session_id, signal).await
            } else {
                Err(format!("Session '{session_id}' not found"))
            }
        })
    }
}

#[cfg(test)]
mod route_absence_tests {
    use super::*;

    #[test]
    fn local_pty_without_remote_metadata_keeps_legacy_route() {
        let peer = LegacyPeer::new(PathBuf::from("unused-no-socket"), vec!["local".into()]);
        let request = DaemonRequest::RemoteSessionDetails {
            session_id: "local".into(),
        };
        for legacy_direct_ssh in [false, true] {
            let response = DaemonResponse::RemoteSessionDetailsOk {
                details: None,
                legacy_direct_ssh,
                paired: None,
            };
            assert!(!peer.forget_explicitly_missing_session(&request, &response));
            assert!(peer.contains_session("local"));
        }
    }

    #[test]
    fn only_explicit_query_absence_removes_legacy_route() {
        for request in [
            DaemonRequest::RemoteSessionDetails {
                session_id: "gone".into(),
            },
            DaemonRequest::DescribeSession {
                session_id: "gone".into(),
            },
        ] {
            let peer = LegacyPeer::new(
                PathBuf::from("unused-no-socket"),
                vec!["gone".into(), "live".into()],
            );
            for code in [None, Some("INTERNAL_ERROR"), Some("REMOTE_UNAVAILABLE")] {
                let response = DaemonResponse::Error {
                    message: "Session not found".into(),
                    code: code.map(str::to_owned),
                    details: None,
                };
                assert!(!peer.forget_explicitly_missing_session(&request, &response));
                assert!(peer.contains_session("gone"));
            }
            let absent = DaemonResponse::Error {
                message: "Gone".into(),
                code: Some("SESSION_NOT_FOUND".into()),
                details: None,
            };
            let write = DaemonRequest::Write {
                session_id: "gone".into(),
                data: vec![],
            };
            assert!(!peer.forget_explicitly_missing_session(&write, &absent));
            assert!(peer.contains_session("gone"));
            assert!(peer.forget_explicitly_missing_session(&request, &absent));
            assert!(!peer.contains_session("gone"));
            assert!(peer.contains_session("live"));
        }
    }
}

/// Air 2026-12-14: after predecessor 1094 exited and removed its socket, every session listing on
/// the successor dialled it again and logged "A legacy daemon did not list its sessions", 853 times
/// in three minutes.
#[cfg(all(test, unix))]
mod dead_peer_listing_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Above every platform's pid limit, so `kill(pid, 0)` answers ESRCH: a predecessor proven gone.
    const EXITED_PID: u32 = 99_999_999;

    fn socket_dir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("fx")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn router() -> SessionRouter {
        SessionRouter::new(Arc::new(TerminalService::default()))
    }

    #[tokio::test]
    async fn an_exited_predecessor_whose_socket_is_gone_is_dropped_on_the_first_listing() {
        let dir = socket_dir();
        let router = router();
        let peer = Arc::new(LegacyPeer::new(
            dir.path().join(format!("legacy-{EXITED_PID}-1.sock")),
            Vec::new(),
        ));
        router.add_legacy_peer(Arc::clone(&peer));

        assert!(router.list_sessions().await.is_empty());
        assert!(peer.is_dead());
        assert!(
            router.legacy_peers().is_empty(),
            "an exited predecessor routing nothing stays routed"
        );
    }

    #[tokio::test]
    async fn an_exited_predecessors_remaining_routes_are_listed_without_dialling_it() {
        let dir = socket_dir();
        let router = router();
        let path = dir.path().join(format!("legacy-{EXITED_PID}-2.sock"));
        let peer = Arc::new(LegacyPeer::new(path.clone(), vec!["orphan".into()]));
        router.add_legacy_peer(Arc::clone(&peer));

        assert_eq!(router.list_sessions().await, vec!["orphan".to_string()]);
        assert!(peer.is_dead());
        // Anything listening at the path now would see a dial; a dead predecessor gets none.
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        assert_eq!(router.list_sessions().await, vec!["orphan".to_string()]);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "a dead predecessor was dialled again"
        );
        // Retained recovery restores or drops the id; until then the route stays.
        assert_eq!(router.legacy_peers().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_live_predecessor_keeps_its_routes_listed_and_is_not_dialled_until_its_backoff_passes(
    ) {
        let dir = socket_dir();
        let router = router();
        // This test process is alive, so its missing socket does not prove the predecessor gone.
        let path = dir
            .path()
            .join(format!("legacy-{}-3.sock", std::process::id()));
        let peer = Arc::new(LegacyPeer::new(path.clone(), vec!["kept".into()]));
        router.add_legacy_peer(Arc::clone(&peer));

        assert_eq!(
            router.list_sessions().await,
            vec!["kept".to_string()],
            "a failed listing hid a live predecessor's session"
        );
        assert!(!peer.is_dead());
        assert!(
            !peer.listing_due(std::time::Instant::now()),
            "the next listing would dial it again at once"
        );

        // During the backoff the route answers, and nothing dials the predecessor.
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        assert_eq!(
            router.list_sessions().await,
            vec!["kept".to_string()],
            "a backoff listing hid a live predecessor's session"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "a predecessor in backoff was dialled"
        );
        assert_eq!(router.legacy_peers().len(), 1);
        assert!(peer.contains_session("kept"));
    }
}

/// A screen read of a legacy-owned session goes through `LegacyPeer::attach_snapshot`: the
/// predecessor sees its connection closed right after `AttachOk`, so no relay task holds it.
#[cfg(all(test, unix))]
mod attach_snapshot_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn legacy_attach_stream_is_not_counted_when_the_predecessor_cannot_be_reached() {
        let socket_dir = tempfile::Builder::new()
            .prefix("fx")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let peer = LegacyPeer::new(
            socket_dir.path().join("missing.sock"),
            vec!["stream-unreachable".into()],
        );
        let hub = Arc::new(AgentStateHub::default());
        let states = hub.subscribe("stream-unreachable");
        let (_client, mut writer) = tokio::io::duplex(64);
        let (_input, mut reader) = tokio::io::duplex(64);
        let result = peer
            .attach_and_stream(
                "stream-unreachable",
                None,
                &mut writer,
                &mut reader,
                states,
                hub,
            )
            .await;
        assert!(
            result.is_err(),
            "a missing predecessor socket must fail the attach"
        );
        assert_eq!(
            crate::daemon::perf_counters::attaches_for_test("stream-unreachable"),
            0
        );
    }

    #[tokio::test]
    async fn daemon_session_service_snapshot_uses_attach_snapshot_and_closes_the_legacy_connection()
    {
        let socket_dir = tempfile::Builder::new()
            .prefix("fx")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let socket_path = socket_dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let predecessor = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            assert!(lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("handshake"));
            write
                .write_all(b"{\"type\":\"handshakeOk\",\"version\":6,\"pid\":1,\"epoch\":1}\n")
                .await
                .unwrap();
            let attach: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                attach,
                DaemonRequest::Attach { ref session_id, after_sequence: Some(4), .. } if session_id == "legacy-screen"
            ));
            write
                .write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"legacy-screen\",\"startSequence\":1,\"endSequence\":5,\"gap\":null,\"history\":\"aGk=\"}\n")
                .await
                .unwrap();
            // A relay task would keep the connection open waiting for output; EOF here proves
            // the caller dropped both halves once AttachOk was parsed.
            let after_ack = lines.next_line().await.unwrap();
            (after_ack, listener)
        });

        let state_dir = tempfile::tempdir().unwrap();
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(state_dir.path().join("config")),
            Some(state_dir.path().join("auth")),
        );
        daemon
            .session_router
            .add_legacy_peer(Arc::new(LegacyPeer::new(
                socket_path,
                vec!["legacy-screen".into()],
            )));

        let snapshot = RemoteSessionBackend::snapshot_with_sequence(
            daemon.session_service.as_ref(),
            "legacy-screen",
            Some(4),
        )
        .await
        .expect("legacy snapshot");
        assert_eq!(snapshot.history, b"hi");
        assert_eq!(snapshot.history_start_sequence, Some(1));
        assert_eq!(snapshot.history_end_sequence, Some(5));

        let (after_ack, listener) = tokio::time::timeout(Duration::from_secs(3), predecessor)
            .await
            .expect("the legacy connection stayed open after AttachOk")
            .unwrap();
        assert_eq!(after_ack, None, "the caller sent more after AttachOk");
        // One connection only: no second attach was opened for a stream.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "a second legacy connection was opened"
        );
    }
}

/// Live fleet QA 2026.1215.90 (O2): after a handover the successor kept the retired predecessor
/// in its routes and polled its gone socket on every session listing, logging each failure.
#[cfg(all(test, unix))]
mod dead_predecessor_listing_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A predecessor socket named for a pid that has exited, left on disk as a refused endpoint.
    fn dead_predecessor_socket(dir: &Path) -> PathBuf {
        let mut process = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = process.id();
        process.wait().unwrap();
        let path = dir.join(format!("legacy-{pid}-1.sock"));
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        path
    }

    fn fixture() -> (tempfile::TempDir, crate::daemon::server::DaemonServer) {
        let dir = tempfile::Builder::new()
            .prefix("fxdp")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(dir.path().join("config")),
            Some(dir.path().join("auth")),
        );
        (dir, daemon)
    }

    #[tokio::test]
    async fn a_dead_predecessor_that_routes_nothing_is_dropped_by_the_first_listing() {
        let (dir, daemon) = fixture();
        let peer = Arc::new(LegacyPeer::new(
            dead_predecessor_socket(dir.path()),
            Vec::new(),
        ));
        daemon.session_router.add_legacy_peer(Arc::clone(&peer));

        daemon.session_router.list_sessions().await;

        assert!(
            daemon.session_router.legacy_peers().is_empty(),
            "a predecessor confirmed gone with nothing left to route is still polled"
        );
    }

    #[tokio::test]
    async fn a_dead_predecessor_still_routing_a_session_stays_and_is_reported_once() {
        let (dir, daemon) = fixture();
        let peer = Arc::new(LegacyPeer::new(
            dead_predecessor_socket(dir.path()),
            vec!["not-restored".into()],
        ));
        daemon.session_router.add_legacy_peer(Arc::clone(&peer));

        daemon.session_router.list_sessions().await;
        daemon.session_router.list_sessions().await;

        // Its session can still be recovered from the route, so the route stays.
        assert!(daemon
            .session_router
            .find_legacy_peer_for_session("not-restored")
            .is_some());
        // It is known dead after the first listing, so the second one never dials it again and
        // the outage is reported once.
        assert!(
            peer.is_dead(),
            "the failed listings were not recorded as one reported outage"
        );
    }
}

/// The SSH `running` flag this router projects is a statement about a live target, so it must
/// read the same transport predicate daemon admission uses
/// (`session_service::ssh_transport_is_live`).
#[cfg(test)]
mod ssh_projection_tests {
    use super::*;

    #[test]
    fn ssh_projection_accepts_every_live_transport_state() {
        use crate::terminal::remote::RemoteConnectionState as S;
        for state in [S::Connected, S::Reconnecting] {
            assert!(
                ssh_projection_running(state),
                "{state:?} still owns a live target and must project as running"
            );
        }
        for state in [S::Disconnected, S::Expired] {
            assert!(
                !ssh_projection_running(state),
                "{state:?} has no live target and must not project as running"
            );
        }
    }

    /// A restored descriptor parks in `Reconnecting` until a redial lands. Nothing dials here:
    /// the connector never answers and its retry delay never elapses, so the state is stable.
    #[cfg(unix)]
    #[tokio::test]
    async fn restored_reconnecting_ssh_session_describes_as_running() {
        struct NeverAnswers;
        impl crate::terminal::remote::Connector for NeverAnswers {
            fn connect<'a>(
                &'a self,
                _: &'a crate::terminal::remote::RemoteSessionDescriptor,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                Arc<dyn crate::terminal::remote::Transport>,
                                crate::ssh::bridge::BridgeError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(std::future::pending::<
                    Result<
                        Arc<dyn crate::terminal::remote::Transport>,
                        crate::ssh::bridge::BridgeError,
                    >,
                >())
            }
            fn delay(
                &self,
                _: u32,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                Box::pin(std::future::pending())
            }
        }

        let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
            NeverAnswers,
        )));
        let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"reconnecting-ssh",
                "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"remote-target"},
                "config":{
                    "host":{"id":"host","label":"host","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"test","home":"/home","temp":"/tmp","git":true},
                    "helper":{"executable":"/helper","root":"/root"},
                    "projectId":"project","projectPath":"/project","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
        terminals.remote().restore(descriptor).unwrap();
        // `restore` publishes `Reconnecting` synchronously, and the unanswered dial can only
        // leave it there.
        assert_eq!(
            terminals
                .remote()
                .details("reconnecting-ssh")
                .unwrap()
                .state,
            crate::terminal::remote::RemoteConnectionState::Reconnecting
        );

        let router = SessionRouter::new(terminals);
        let details = router.describe_session("reconnecting-ssh").await.unwrap();
        assert!(
            details.running,
            "a restored Reconnecting SSH session must project as running"
        );
        assert_eq!(details.workspace_id.as_deref(), Some("project"));
        assert_eq!((details.cols, details.rows), (80, 24));
    }

    /// Regression: `SessionRouter::describe_session` reports `hub_owned: true` for SSH
    /// controller sessions in `TerminalService::remote()`, so `ReferenceScreenCache` must serve
    /// them from the shared hub mirror (`screen_hub`) without falling back to `ScreenPeerReplay`
    /// / `ScreenFull`, while `grid_hub` stays `None` for WebSocket grid streams.
    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_controller_session_serves_reference_screen_from_shared_mirror() {
        use crate::daemon::perf_counters::Counter;
        use crate::remote::reference_chat::screen_cache::ReferenceScreenCache;

        struct NeverAnswers;
        impl crate::terminal::remote::Connector for NeverAnswers {
            fn connect<'a>(
                &'a self,
                _: &'a crate::terminal::remote::RemoteSessionDescriptor,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                Arc<dyn crate::terminal::remote::Transport>,
                                crate::ssh::bridge::BridgeError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(std::future::pending())
            }
            fn delay(
                &self,
                _: u32,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                Box::pin(std::future::pending())
            }
        }

        let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
            NeverAnswers,
        )));
        let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"ssh-mirror-read",
                "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"remote-target"},
                "config":{
                    "host":{"id":"host","label":"host","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"test","home":"/home","temp":"/tmp","git":true},
                    "helper":{"executable":"/helper","root":"/root"},
                    "projectId":"project","projectPath":"/project","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
        terminals.remote().restore(descriptor).unwrap();

        let router = SessionRouter::new(Arc::clone(&terminals));
        let details = router.describe_session("ssh-mirror-read").await.unwrap();
        assert!(
            details.hub_owned,
            "SSH controller session must be hub_owned"
        );
        assert!(
            router.grid_hub("ssh-mirror-read").is_none(),
            "WebSocket grid_hub keeps SSH sessions on private parsers"
        );
        assert!(
            router.screen_hub("ssh-mirror-read").is_some(),
            "read-only screen_hub must expose the SSH controller's shared output hub"
        );

        let cache = ReferenceScreenCache::new();
        // Repeated reads while empty (Reconnecting, 0 output) must hit ScreenMirror directly.
        for _ in 0..3 {
            let empty = cache
                .read_passive(&router, "ssh-mirror-read")
                .await
                .unwrap();
            assert!(empty.text.is_empty());
            assert_eq!((empty.cols, empty.rows), (80, 24));
        }

        terminals
            .output_hub()
            .publish("ssh-mirror-read", b"omarchy prompt $ \r\n".to_vec())
            .expect("published to shared hub");
        let after = cache.read(&router, "ssh-mirror-read").await.unwrap();
        assert!(
            after.text.contains("omarchy prompt $"),
            "expected hub mirror text, got {:?}",
            after.text
        );
        assert_eq!(cache.counted(Counter::ScreenMirror), 4);
        assert_eq!(cache.counted(Counter::ScreenPeerReplay), 0);
        assert_eq!(cache.counted(Counter::ScreenFull), 0);
        assert_eq!(cache.mirrors_built(), 0);
    }

    #[test]
    fn paired_session_stays_excluded_from_screen_hub() {
        let terminals = Arc::new(TerminalService::default());
        let paired_id = "daemon-session:deadbeef";
        drop(terminals.output_hub().register_session(paired_id));
        let router = SessionRouter::new(terminals);
        assert!(router.grid_hub(paired_id).is_none());
        assert!(router.screen_hub(paired_id).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ended_session_without_output_hub_never_inflates_peer_replay_or_full() {
        use crate::daemon::perf_counters::Counter;
        use crate::remote::reference_chat::screen_cache::{
            ReferenceScreenCache, ReferenceScreenReadError,
        };

        struct NeverAnswers;
        impl crate::terminal::remote::Connector for NeverAnswers {
            fn connect<'a>(
                &'a self,
                _: &'a crate::terminal::remote::RemoteSessionDescriptor,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                Arc<dyn crate::terminal::remote::Transport>,
                                crate::ssh::bridge::BridgeError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(std::future::pending())
            }
            fn delay(
                &self,
                _: u32,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                Box::pin(std::future::pending())
            }
        }

        let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
            NeverAnswers,
        )));
        let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"ssh-ended-no-hub",
                "target":{"hostId":"h","ownerId":"o","epoch":"1","backendSessionId":"r-ended"},
                "config":{
                    "host":{"id":"h","label":"h","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"t","home":"/tmp","temp":"/tmp","git":true},
                    "helper":{"executable":"/h","root":"/r"},
                    "projectId":"local","projectPath":"/p","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req-ended","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
        terminals.remote().restore(descriptor).unwrap();
        // Simulate EOF teardown having already removed the session from output_hub while the
        // session registry still lists it.
        terminals.output_hub().remove_session("ssh-ended-no-hub");

        let router = SessionRouter::new(Arc::clone(&terminals));
        let details = router.describe_session("ssh-ended-no-hub").await.unwrap();
        assert!(
            !details.hub_owned,
            "a session whose output_hub entry is gone must not claim hub_owned"
        );
        let cache = ReferenceScreenCache::new();
        for _ in 0..3 {
            let err = cache
                .read_passive(&router, "ssh-ended-no-hub")
                .await
                .unwrap_err();
            assert!(matches!(err, ReferenceScreenReadError::Attach(_)));
        }
        assert_eq!(cache.counted(Counter::ScreenMirror), 0);
        assert_eq!(cache.counted(Counter::ScreenPeerReplay), 0);
        assert_eq!(cache.counted(Counter::ScreenFull), 0);
        assert_eq!(cache.mirrors_built(), 0);
    }
}

#[cfg(all(test, unix))]
mod legacy_recovery_tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn status(state: &str, generation: u64, cursor: u64, failure: serde_json::Value) -> String {
        serde_json::json!({
            "type": "remoteStatus", "sessionId": "s", "state": state, "generation": generation,
            "failure": failure, "replayGap": null,
            "descriptor": {"backendSessionId": "s", "hostId": "host", "remoteCursor": cursor.to_string()},
        })
        .to_string()
    }

    /// Fake predecessor: answers handshakes, `RemoteSessionDetails` with a live session, and an
    /// `Attach` with `attachOk` followed by `frames`.
    fn fake_predecessor(
        listener: UnixListener,
        frames: Vec<String>,
    ) -> tokio::task::JoinHandle<()> {
        let details: crate::terminal::remote::RemoteSessionDetails = serde_json::from_value(serde_json::json!({
            "descriptor": {
                "backendSessionId": "s",
                "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target-s"},
                "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
                "clientRequestId": "s-request", "remoteCursor": "0", "cols": 80, "rows": 24
            },
            "state": "connected", "generation": 1, "attempts": 0, "failure": null, "replayGap": null, "pid": null
        }))
        .unwrap();
        let details_line = serde_json::to_string(&DaemonResponse::RemoteSessionDetailsOk {
            details: Some(Box::new(details)),
            legacy_direct_ssh: false,
            paired: None,
        })
        .unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let frames = frames.clone();
                let details_line = details_line.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let mut reply = match serde_json::from_str::<DaemonRequest>(&line) {
                            Ok(DaemonRequest::Handshake { .. }) => {
                                "{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}"
                                    .to_string()
                            }
                            Ok(DaemonRequest::RemoteSessionDetails { .. }) => details_line.clone(),
                            Ok(DaemonRequest::Attach { .. }) => {
                                let mut lines = vec!["{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}".to_string()];
                                lines.extend(frames.iter().cloned());
                                lines.join("\n")
                            }
                            _ => return,
                        };
                        reply.push('\n');
                        if write.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        })
    }

    #[tokio::test]
    async fn legacy_status_dedup_recovery_yields_only_state_or_generation_changes() {
        use crate::remote::backend::RemoteRecoveryStatus;
        use crate::terminal::remote::RemoteConnectionState as S;
        use std::os::unix::fs::PermissionsExt;
        let null = serde_json::Value::Null;
        let failure = serde_json::json!({"kind":"transport","message":"reset"});
        let output = |sequence: u64| {
            serde_json::json!({"type":"output","sessionId":"s","sequence":sequence,"data":"eA=="})
                .to_string()
        };
        let mut frames = Vec::new();
        for cursor in 0..500u64 {
            frames.push(status("connected", 1, cursor, null.clone()));
            frames.push(output(cursor + 1));
        }
        frames.extend([
            status("reconnecting", 1, 500, null.clone()),
            status("reconnecting", 1, 501, failure.clone()),
            status("reconnecting", 2, 502, failure.clone()),
            status("reconnecting", 2, 503, failure),
            "{\"type\":\"exit\",\"sessionId\":\"s\",\"exitCode\":0}".to_string(),
            // Never read: exit ends the stream.
            status("expired", 3, 504, null),
        ]);
        let dir = tempfile::Builder::new()
            .prefix("fx")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("daemon.sock");
        let predecessor = fake_predecessor(UnixListener::bind(&path).unwrap(), frames);
        let peer = LegacyPeer::new(path, vec!["s".into()]);
        let stream = peer
            .recovery("s")
            .await
            .unwrap()
            .expect("a live predecessor session has a recovery stream");
        let statuses: Vec<RemoteRecoveryStatus> =
            tokio::time::timeout(Duration::from_secs(10), stream.collect())
                .await
                .expect("the recovery stream must end at the exit frame");
        // The shared feed is a watch channel, so a reader may skip an intermediate transition, but
        // it must never see the same status twice in a row and must end on the last one.
        assert!(
            statuses.windows(2).all(|pair| pair[0] != pair[1]),
            "a repeated status reached the reader: {statuses:?}"
        );
        assert_eq!(
            statuses.last(),
            Some(&RemoteRecoveryStatus {
                state: S::Reconnecting,
                generation: 2
            })
        );
        predecessor.abort();
    }
}
