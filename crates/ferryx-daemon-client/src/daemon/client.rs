// allow: SIZE_OK — Daemon client UDS connection management, retries, and streaming channels
use crate::daemon::protocol::restore_segmented_history;
use crate::daemon::protocol::{
    DaemonRemoteEvent, DaemonRemoteStatus, DaemonRequest, DaemonResponse, DaemonSessionDetails,
    DaemonStreamMessage, DesktopPresenceUpdate, SessionSummaries, TerminalStartup,
    DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1, LIST_SESSION_SUMMARIES_CAPABILITY,
};
use crate::daemon::protocol::{
    LocalSplitEnvelope, PreparedLocalSplit, SplitDelivery, SplitIdentity, SplitOperationResult,
    LOCAL_SPLIT_LIFECYCLE_CAPABILITY, LOCAL_SPLIT_VALIDITY_MS,
};
use crate::daemon::runtime_fs::validate_runtime_socket_path;
use crate::remote::auth::{DeviceInfo, DevicePermission};
use crate::remote::protocol::{RemoteActiveDesktopSelection, RemoteGrantInfo};
use crate::remote::state::RemoteGatewayConfig;
use crate::session::PersistedWorkspaceSession;
use crate::terminal::output_hub::ReplayGap;
use crate::terminal::TerminalSignal;
use bytes::Bytes;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::runtime_paths::get_socket_path;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(not(unix))]
pub use tokio::net::TcpStream as DaemonStream;
#[cfg(unix)]
pub use tokio::net::UnixStream as DaemonStream;
use tokio::sync::mpsc;
use tokio::sync::Mutex;

use crate::daemon::protocol::{
    TunnelForgetHostRequest, TunnelForgetHostResponse, TunnelInvalidateHostRequest,
    TunnelInvalidateHostResponse, TunnelListResponse, TunnelSpecsResetResponse,
    TunnelSpecsSaveRequest, TunnelSpecsSaveResponse, TunnelStartRequest, TunnelStartResponse,
    TunnelStopRequest, TunnelStopResponse,
};

/// A daemon grid stream: its frames and the sender for resizes on the same connection.
pub type GridSubscription = (
    mpsc::Receiver<crate::remote::protocol::RemoteGridFrame>,
    mpsc::Sender<(u16, u16)>,
);

pub struct DaemonAttachment {
    pub session_id: String,
    pub epoch: u64,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub gap: Option<ReplayGap>,
    pub history: Bytes,
    pub history_segments: Vec<crate::terminal::output_hub::HistorySegment>,
    pub pty_cols: Option<u16>,
    pub pty_rows: Option<u16>,
    pub remote_generation: Option<u64>,
    pub vt_query_ownership: crate::daemon::protocol::VtQueryOwnership,
    pub messages: mpsc::Receiver<DaemonStreamMessage<'static>>,
    pub stream_task: tokio::task::JoinHandle<()>,
}

#[cfg(test)]
mod transport_pair_tests {
    use super::*;

    #[test]
    fn an_absent_or_empty_token_is_not_a_credential() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("daemon.token");
        // Nothing published yet: a reader must treat the pair as incomplete, never as a credential
        // it can present.
        assert_eq!(read_transport_token_at(&token_path), None);
        fs::write(&token_path, "   \n").unwrap();
        assert_eq!(read_transport_token_at(&token_path), None);
        fs::write(&token_path, " 9Zq3r8Tf2kLp\n").unwrap();
        assert_eq!(
            read_transport_token_at(&token_path).as_deref(),
            Some("9Zq3r8Tf2kLp")
        );
    }

    #[test]
    fn a_rejected_credential_is_reread_and_no_other_error_is() {
        // The daemon's rejection of the credential is the straddled pair: the token was published
        // by one boot and the port by another, so the pair is re-read rather than reported. The
        // error code callers see is unchanged.
        let rejected = handshake_error_for_response(
            "Daemon connection rejected: transport token missing or invalid".into(),
            Some("TRANSPORT_UNAUTHORIZED"),
        );
        assert!(transport_pair_is_stale(&rejected));
        assert_eq!(rejected.code, IpcErrorCode::InternalError);

        // A credential that was not on disk is the same condition, reached without a daemon
        // round-trip.
        assert!(transport_pair_is_stale(&transport_pair_stale_error(
            "daemon transport token was not published when its port was read"
        )));

        for unrelated in [
            handshake_error_for_response("boom".into(), Some("INTERNAL_ERROR")),
            handshake_error_for_response("boom".into(), None),
            IpcError::new(IpcErrorCode::IoError, "unrelated")
                .with_details(serde_json::json!({ "type": "ambiguousDelivery" })),
        ] {
            assert!(
                !transport_pair_is_stale(&unrelated),
                "an error that is not a rejected credential must never be retried as one"
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonSpawnResult {
    pub session_id: String,
    pub epoch: u64,
    pub session: DaemonSessionDetails,
}

/// Maximum time a client waits for a restarting daemon to accept connections again.
pub const DAEMON_RESTART_WAIT: Duration = Duration::from_secs(30);

/// Environment variable overriding [`DAEMON_RESTART_WAIT`] (milliseconds), primarily for tests
/// and fast probes.
pub const DAEMON_WAIT_MS_ENV: &str = "FERRYX_DAEMON_WAIT_MS";

const RESTART_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
const RESTART_BACKOFF_MAX: Duration = Duration::from_millis(1000);

/// Resolves the daemon restart tolerance wait budget from optional CLI overrides and env value.
/// `--no-wait` always forces [`Duration::ZERO`]; otherwise `--daemon-wait-ms` wins over
/// `FERRYX_DAEMON_WAIT_MS`, falling back to [`DAEMON_RESTART_WAIT`].
pub fn resolve_daemon_restart_wait(
    cli_override_ms: Option<u64>,
    env_ms: Option<&str>,
    no_wait: bool,
) -> Duration {
    if no_wait {
        return Duration::ZERO;
    }
    if let Some(ms) = cli_override_ms {
        return Duration::from_millis(ms);
    }
    if let Some(ms) = env_ms.and_then(|raw| raw.trim().parse::<u64>().ok()) {
        return Duration::from_millis(ms);
    }
    DAEMON_RESTART_WAIT
}

/// Returns the effective daemon restart wait budget from `FERRYX_DAEMON_WAIT_MS` or
/// [`DAEMON_RESTART_WAIT`].
pub fn daemon_restart_wait_from_env() -> Duration {
    let env_val = std::env::var(DAEMON_WAIT_MS_ENV).ok();
    resolve_daemon_restart_wait(None, env_val.as_deref(), false)
}

fn next_restart_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(RESTART_BACKOFF_MAX)
}

/// Message of the HostUnavailable error an existing-only client returns when no daemon owns the
/// endpoint (as opposed to one that exists but did not answer).
pub const EXISTING_ONLY_NO_DAEMON_MESSAGE: &str = "No daemon is running on this machine";

/// Code of the paired-host error an existing-only client returns when no daemon owns the
/// endpoint.
pub const DAEMON_NOT_RUNNING: &str = "DAEMON_NOT_RUNNING";

/// Code of the paired-host / IPC error returned when a daemon endpoint exists on this machine
/// but access is denied (e.g. socket permission denied or failed ownership/trust validation).
pub const DAEMON_ACCESS_DENIED: &str = "DAEMON_ACCESS_DENIED";

/// Message of the DaemonAccessDenied error returned when a daemon endpoint exists but access was
/// refused (never telling the user to start the daemon).
pub const EXISTING_ONLY_ACCESS_DENIED_MESSAGE: &str =
    "A daemon endpoint exists on this machine, but access was denied (check socket permissions or owner)";

/// Message of the HostUnavailable error an existing-only client returns when a daemon endpoint
/// exists but cannot be reached (untrusted socket, or access refused).
pub const EXISTING_ONLY_UNREACHABLE_MESSAGE: &str =
    "A daemon endpoint exists on this machine but could not be reached";

/// An existing-only client found a daemon speaking another protocol and leaves it alone.
fn existing_only_mismatch() -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonUpdatePending,
        "The running daemon speaks another protocol version",
    )
}

/// The pid of the daemon that answers on this machine's canonical endpoint, or `None` when no live
/// daemon owns it.
///
/// Read-only and side-effect free: it opens its own connection, handshakes, and drops it without
/// touching the upgrade path. A daemon that lost the instance-lock race uses this to tell "another
/// process already serves every session" - nothing left to do, exit cleanly - apart from "this
/// machine has no daemon", which is a real failure worth a non-zero exit and a supervisor restart.
#[cfg(unix)]
pub async fn endpoint_owner_pid() -> Option<u32> {
    endpoint_owner_pid_at(&ferryx_foundation::runtime_paths::get_socket_path()).await
}

/// [`endpoint_owner_pid`] against an explicit socket path, so the probe is testable without a
/// process-wide socket location.
#[cfg(unix)]
pub async fn endpoint_owner_pid_at(socket_path: &Path) -> Option<u32> {
    let stream = tokio::net::UnixStream::connect(socket_path).await.ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let mut json = serde_json::to_string(&DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    })
    .ok()?;
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.ok()?;
    write_half.flush().await.ok()?;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .ok()?
        .ok()?;
    if read == 0 {
        return None;
    }
    match serde_json::from_str::<DaemonResponse>(&line) {
        Ok(DaemonResponse::HandshakeOk { pid, .. }) => Some(pid),
        _ => None,
    }
}

#[cfg(not(unix))]
pub async fn endpoint_owner_pid() -> Option<u32> {
    endpoint_owner_pid_at(&ferryx_foundation::runtime_paths::get_socket_path()).await
}

/// [`endpoint_owner_pid`] against an explicit `daemon.port` path on Windows/non-Unix, using the
/// sibling `daemon.token` file for loopback handshake authentication.
#[cfg(not(unix))]
pub async fn endpoint_owner_pid_at(port_path: &Path) -> Option<u32> {
    let port_path = port_path.to_path_buf();
    let (port, token) = ferryx_foundation::blocking::run_blocking(move || {
        let endpoint = (|| {
            let port: u16 = fs::read_to_string(&port_path).ok()?.trim().parse().ok()?;
            let token = read_transport_token_for(&port_path)?;
            Some((port, token))
        })();
        Ok(endpoint)
    })
    .await
    .ok()??;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream = tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let mut json = serde_json::to_string(&DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: Some(token),
    })
    .ok()?;
    json.push('\n');
    tokio::time::timeout(
        Duration::from_secs(2),
        write_half.write_all(json.as_bytes()),
    )
    .await
    .ok()?
    .ok()?;
    let _ = tokio::time::timeout(Duration::from_secs(2), write_half.flush()).await;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .ok()?
        .ok()?;
    if read == 0 {
        return None;
    }
    match serde_json::from_str::<DaemonResponse>(&line) {
        Ok(DaemonResponse::HandshakeOk { pid, .. }) => Some(pid),
        _ => None,
    }
}

#[cfg(all(test, not(unix)))]
mod endpoint_owner_probe_windows_tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn a_live_windows_daemon_reports_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let port_path = dir.path().join("daemon.port");
        fs::write(&port_path, port.to_string()).unwrap();
        fs::write(dir.path().join("daemon.token"), "probe-tok").unwrap();

        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                DaemonRequest::Handshake { token, .. } => {
                    assert_eq!(token.as_deref(), Some("probe-tok"));
                }
                other => panic!("expected Handshake, got {other:?}"),
            }
            let mut reply = serde_json::to_string(&DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                pid: 4242,
                epoch: 7,
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            })
            .unwrap();
            reply.push('\n');
            write.write_all(reply.as_bytes()).await.unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&port_path).await, Some(4242));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_windows_endpoint_owns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            endpoint_owner_pid_at(&dir.path().join("daemon.port")).await,
            None
        );
    }
}

#[cfg(all(test, unix))]
mod endpoint_owner_probe_tests {
    use super::*;
    use tokio::io::BufReader;

    fn handshake_reply(pid: u32) -> String {
        let mut reply = serde_json::to_string(&DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid,
            epoch: 7,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        })
        .unwrap();
        reply.push('\n');
        reply
    }

    #[tokio::test]
    async fn a_live_daemon_reports_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).unwrap(),
                DaemonRequest::Handshake { .. }
            ));
            write
                .write_all(handshake_reply(4242).as_bytes())
                .await
                .unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&socket).await, Some(4242));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_or_unrelated_endpoint_owns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("nothing.sock");
        assert_eq!(endpoint_owner_pid_at(&absent).await, None);

        let socket = dir.path().join("unrelated.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let mut reply = serde_json::to_string(&DaemonResponse::Pong).unwrap();
            reply.push('\n');
            write.write_all(reply.as_bytes()).await.unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&socket).await, None);
        peer.await.unwrap();
    }
}
/// Reads a published transport token from `path`. An absent file, or one holding only whitespace,
/// is no credential at all: it is reported as absent so a reader treats the pair it is reading as
/// incomplete rather than presenting an empty token the daemon rejects.
#[cfg(any(not(unix), test))]
fn read_transport_token_at(path: &Path) -> Option<String> {
    let token = fs::read_to_string(path).ok()?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

/// Reads this boot's daemon transport token: the bearer credential the loopback transport
/// requires on the first frame before it dispatches a request. The daemon publishes the token
/// beside the port it binds, so a connection made before the daemon exists simply has none and
/// is rejected by the daemon exactly like a wrong one.
#[cfg(not(unix))]
pub fn read_transport_token() -> Option<String> {
    read_transport_token_at(&crate::daemon::runtime_fs::get_transport_token_path())
}

/// Unix authenticates the transport by socket ownership and mode, so it presents no token and
/// touches no file.
#[cfg(unix)]
pub fn read_transport_token() -> Option<String> {
    None
}

/// Reads the transport token published beside endpoint, the port file a client is bound to. The
/// daemon writes daemon.token next to daemon.port, so for the canonical endpoint this is exactly
/// [read_transport_token]; a client bound to another endpoint (an isolated runtime or a test
/// fixture) presents the token of that endpoint instead of the per-user runtime's one.
#[cfg(not(unix))]
pub fn read_transport_token_for(endpoint: &Path) -> Option<String> {
    read_transport_token_at(&endpoint.with_file_name("daemon.token"))
}

#[cfg(unix)]
pub fn read_transport_token_for(_endpoint: &Path) -> Option<String> {
    None
}

/// The code the daemon answers with when the credential it was presented cannot belong to the
/// port it answered on.
const TRANSPORT_UNAUTHORIZED_CODE: &str = "TRANSPORT_UNAUTHORIZED";

/// The detail type marking the one failure a straddled pair is retried from.
const TRANSPORT_PAIR_STALE_DETAIL: &str = "transportPairStale";

/// The error a token and a port published by different boots are reported as, and the shape
/// `transport_pair_is_stale` recognises.
fn transport_pair_stale_error(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::InternalError, message)
        .with_details(json!({ "type": TRANSPORT_PAIR_STALE_DETAIL }))
}

/// Whether an attempt failed because the token and the port it read were published by different
/// boots.
///
/// A credential the daemon rejects and a credential that was not on disk when the port was read
/// are the same condition, so both are recognised here and neither is reused.
fn transport_pair_is_stale(error: &IpcError) -> bool {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some(TRANSPORT_PAIR_STALE_DETAIL)
}

/// The error one daemon response is reported as.
///
/// The daemon answers a credential it rejects with `TRANSPORT_UNAUTHORIZED`; that is the straddled
/// pair `connect_and_handshake` re-reads, so it is marked here and every other response keeps the
/// error shape it had.
fn handshake_error_for_response(message: String, code: Option<&str>) -> IpcError {
    if code == Some(TRANSPORT_UNAUTHORIZED_CODE) {
        transport_pair_stale_error(message)
    } else if code == Some("DAEMON_RETIRED") {
        IpcError::new(IpcErrorCode::HostUnavailable, message)
            .with_details(serde_json::json!({ "type": "daemonRetired" }))
    } else {
        IpcError::new(IpcErrorCode::InternalError, message)
    }
}

#[derive(Debug)]
pub struct RequestAttemptError {
    error: Box<IpcError>,
    may_have_been_delivered: bool,
    /// The peer closed before any reply byte arrived. Delivery is still ambiguous:
    /// the request may have executed before the connection or acknowledgment was lost.
    peer_closed_before_reply: bool,
}

impl RequestAttemptError {
    fn not_delivered(error: IpcError) -> Self {
        Self {
            error: Box::new(error),
            may_have_been_delivered: false,
            peer_closed_before_reply: false,
        }
    }

    fn ambiguous(error: IpcError) -> Self {
        Self {
            error: Box::new(error),
            may_have_been_delivered: true,
            peer_closed_before_reply: false,
        }
    }

    fn peer_closed(error: IpcError) -> Self {
        Self {
            peer_closed_before_reply: true,
            ..Self::ambiguous(error)
        }
    }

    /// The error a failed write or flush is reported as.
    fn from_send_error(error: std::io::Error, what: &str) -> Self {
        let closed = matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
        );
        let error = IpcError::new(
            IpcErrorCode::IoError,
            format!("Request {what} failed: {error}"),
        );
        if closed {
            Self::peer_closed(error)
        } else {
            Self::ambiguous(error)
        }
    }

    fn into_ipc_error(self, req: &DaemonRequest, report_ambiguous: bool) -> IpcError {
        if report_ambiguous && self.may_have_been_delivered {
            ambiguous_delivery_error(req, &self.error)
        } else {
            *self.error
        }
    }
}

pub fn manual_ssh_response(
    resp: DaemonResponse,
) -> Result<Option<crate::terminal::manual_ssh::ManualSshProcess>, IpcError> {
    use crate::terminal::manual_ssh::{CODE_AMBIGUOUS, CODE_CHANGED, CODE_IO, CODE_UNSUPPORTED};
    match resp {
        DaemonResponse::ManualSshOk { ssh } => Ok(ssh),
        DaemonResponse::Error { message, code, .. } => Err(match code.as_deref() {
            Some(CODE_AMBIGUOUS | CODE_CHANGED | CODE_UNSUPPORTED) => {
                IpcError::new(IpcErrorCode::Unsupported, message)
                    .with_details(serde_json::json!({ "code": code }))
            }
            Some("SESSION_NOT_FOUND") => IpcError::new(IpcErrorCode::SessionNotFound, message),
            Some(CODE_IO) => IpcError::new(IpcErrorCode::IoError, message)
                .with_details(serde_json::json!({ "code": code })),
            Some(_) => IpcError::new(IpcErrorCode::InternalError, message),
            None => IpcError::new(
                IpcErrorCode::DaemonProtocolMismatch,
                format!("Daemon cannot inspect manual SSH sessions: {message}"),
            ),
        }),
        _ => Err(IpcError::internal("Unexpected daemon response")),
    }
}

/// Maps a daemon reply to a write outcome, keeping the daemon's code and details.
fn write_response(resp: DaemonResponse) -> Result<(), IpcError> {
    match resp {
        DaemonResponse::WriteOk => Ok(()),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = local_control_error(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::new(
            IpcErrorCode::InternalError,
            "Unexpected daemon response",
        )),
    }
}

/// Maps a daemon's outcome acknowledgement reply by its structured code, keeping
/// the code in the details so the desktop can tell the failures apart.
pub fn acknowledge_outcome_response(resp: DaemonResponse) -> Result<(), IpcError> {
    match resp {
        DaemonResponse::AcknowledgeAgentOutcomeOk => Ok(()),
        DaemonResponse::Error { message, code, .. } => {
            let kind = match code.as_deref() {
                Some("SESSION_NOT_FOUND") => IpcErrorCode::SessionNotFound,
                Some("OUTCOME_ACK_NO_MIRROR" | "OUTCOME_ACK_UNSUPPORTED") => {
                    IpcErrorCode::Unsupported
                }
                Some("OUTCOME_ACK_UNCERTAIN") => IpcErrorCode::Timeout,
                Some("OUTCOME_ACK_UNREACHABLE") => IpcErrorCode::HostUnavailable,
                _ => IpcErrorCode::InternalError,
            };
            let error = IpcError::new(kind, message);
            Err(match code {
                Some(code) => error.with_details(json!({ "code": code })),
                None => error,
            })
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon acknowledge agent outcome response",
        )),
    }
}

/// A layout or view request without a document. The code tells a refusal from an owner whose document
/// is unknown for now.
fn grant_request_error(response: DaemonResponse) -> IpcError {
    let message = match response {
        DaemonResponse::Error { message, .. } => message,
        _ => "Unexpected daemon response".to_string(),
    };
    IpcError::new(IpcErrorCode::InternalError, message)
}

fn document_refusal(response: DaemonResponse) -> IpcError {
    let DaemonResponse::Error { message, code, .. } = response else {
        return IpcError::internal("Unexpected daemon response");
    };
    let code = code.map_or(IpcErrorCode::InternalError, |code| {
        IpcErrorCode::from_code_str(&code)
    });
    IpcError::new(code, message)
}

#[cfg(test)]
mod document_refusal_tests {
    use super::*;

    #[test]
    fn an_invalid_order_keeps_its_code() {
        let error = document_refusal(DaemonResponse::Error {
            message: "INVALID_REQUEST".into(),
            code: Some("INVALID_REQUEST".into()),
            details: None,
        });
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
    }
}

/// A daemon that serves the prompt requests types every failure, so an untyped error is a daemon
/// that predates them.
fn agent_prompt_failure(response: DaemonResponse) -> IpcError {
    match response {
        DaemonResponse::Error { message, code: Some(code), details } => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            if details.is_some() {
                error.details = details;
            }
            error
        }
        DaemonResponse::Error { .. } => IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx daemon predates agent prompt answers; they work after the daemon restarts",
        ),
        _ => IpcError::internal("Unexpected daemon agent prompt response"),
    }
}

pub fn tunnel_response_error(response: DaemonResponse) -> IpcError {
    match response {
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = IpcError::new(
                code.as_deref()
                    .map(IpcErrorCode::from_code_str)
                    .unwrap_or(IpcErrorCode::InternalError),
                message,
            );
            error.details = details;
            error
        }
        DaemonResponse::WorktreeError { error } => error,
        _ => IpcError::internal("Unexpected daemon tunnel response"),
    }
}

pub fn request_is_retry_safe(req: &DaemonRequest) -> bool {
    match req {
        DaemonRequest::BrowserSyncCall { op } => return op.is_retry_safe(),
        DaemonRequest::BrowserLibraryCall { op } => return op.is_retry_safe(),
        _ => {}
    }
    matches!(
        req,
        DaemonRequest::Handshake { .. }
            | DaemonRequest::Ping
            | DaemonRequest::MachineSessionDetail { .. }
            // Note: DaemonRequest::Spawn is intentionally NOT retry-safe after write: its
            // `client_request_id` idempotency cache is in-memory only and does not survive a
            // daemon restart. Pre-write connect/send retries are still permitted when
            // `!error.may_have_been_delivered`.
            // Idempotent: an unchanged registration is a no-op and a root mismatch is the same
            // deterministic error, so a stale pooled connection may be retried.
            | DaemonRequest::RegisterWorkspace { .. }
            | DaemonRequest::Hibernate { .. }
            | DaemonRequest::Suspend { .. }
            | DaemonRequest::Resume { .. }
            | DaemonRequest::ListSessions
            | DaemonRequest::ListSessionSummaries
            | DaemonRequest::DescribeLiveSessions
            | DaemonRequest::DirectPathStatus
            | DaemonRequest::SpawnOperationStatus { .. }
            | DaemonRequest::ResourceUsage
            | DaemonRequest::ResourceProcesses { .. }
            | DaemonRequest::PermissionsStatus
            | DaemonRequest::TurnSources { .. }
            | DaemonRequest::AgentPromptGet { .. }
            | DaemonRequest::DescribeSession { .. }
            | DaemonRequest::DiscoverAgentSession { .. }
            | DaemonRequest::ResetAgentState { .. }
            | DaemonRequest::InputOwnershipStatus { .. }
            | DaemonRequest::AcknowledgeAgentOutcome { .. }
            | DaemonRequest::LoadSession
            | DaemonRequest::RemoteSetActiveSelection { .. }
            | DaemonRequest::RemoteSetWindowFocused { .. }
            | DaemonRequest::UpdateDesktopPresence { .. }
            | DaemonRequest::SetSessionVisibility { .. }
            | DaemonRequest::SessionMute { .. }
            | DaemonRequest::PairedTerminalDescriptor { .. }
            | DaemonRequest::RetryPairedSession { .. }
            | DaemonRequest::PairedRecoveryOutcome { .. }
            | DaemonRequest::PairedLoadHistory { .. }
            | DaemonRequest::UpgradeBinary { .. }
            | DaemonRequest::RemoteSessionDetails { .. }
            | DaemonRequest::RetryRemoteSession { .. }
            | DaemonRequest::RetryPaneRestore { .. }
            | DaemonRequest::SupervisorSnapshot { .. }
            | DaemonRequest::SupervisorReadV1 { .. }
            | DaemonRequest::SupervisorSetup {
                request: crate::daemon::protocol::SupervisorSetupAction::Status
                    | crate::daemon::protocol::SupervisorSetupAction::ProjectMemory,
                ..
            }
            | DaemonRequest::AgentMemoryBlock { .. }
            | DaemonRequest::AgentControl {
                request: ferryx_agent_control_proto::AgentControlOp::List
                    | ferryx_agent_control_proto::AgentControlOp::Read { .. }
                    | ferryx_agent_control_proto::AgentControlOp::Events { .. }
                    | ferryx_agent_control_proto::AgentControlOp::Wait { .. }
                    | ferryx_agent_control_proto::AgentControlOp::WaitMulti { .. }
                    | ferryx_agent_control_proto::AgentControlOp::TurnResult { .. }
                    | ferryx_agent_control_proto::AgentControlOp::HostResources(_),
                ..
            }
            | DaemonRequest::AgentControlSettingsGet
            | DaemonRequest::SupervisorSettings { enabled: None, .. }
            | DaemonRequest::SupervisorBots {
                request: crate::daemon::protocol::SupervisorBotsAction::List
            }
            // A read either answered the stored revision or parked; either answer is repeatable.
            | DaemonRequest::LayoutGet { .. }
            | DaemonRequest::WorkspaceViewGet { .. }
            | DaemonRequest::ListCatalogProjects
            | DaemonRequest::ReferenceChatIdentity
            // Readiness never mutates and answers the same either side of a handover gap.
            | DaemonRequest::VaultStatusV1
            // Read-only browser registry snapshot is repeatable across reconnects.
            | DaemonRequest::BrowserRegistryGet { .. }
    ) || team_machine_kind(req).is_some_and(TeamMachineRequestKind::is_retry_safe)
}

/// The frozen team-machine contract of `req`, or `None` for every other request.
fn team_machine_kind(req: &DaemonRequest) -> Option<TeamMachineRequestKind> {
    Some(match req {
        DaemonRequest::AgentGuardRulesGet { .. } => TeamMachineRequestKind::AgentGuardRulesGet,
        DaemonRequest::AgentGuardRulesSet { .. } => TeamMachineRequestKind::AgentGuardRulesSet,
        DaemonRequest::CommitOwnerResolve { .. } => TeamMachineRequestKind::CommitOwnerResolve,
        DaemonRequest::HistorySearchCrossProvider { .. } => {
            TeamMachineRequestKind::HistorySearchCrossProvider
        }
        DaemonRequest::WorkloadWindowAcquire { .. } => {
            TeamMachineRequestKind::WorkloadWindowAcquire
        }
        DaemonRequest::WorkloadWindowRelease { .. } => {
            TeamMachineRequestKind::WorkloadWindowRelease
        }
        DaemonRequest::AccountProfilesList { .. } => TeamMachineRequestKind::AccountProfilesList,
        DaemonRequest::AccountProfilesUpsert { .. } => {
            TeamMachineRequestKind::AccountProfilesUpsert
        }
        DaemonRequest::AccountProfilesDelete { .. } => {
            TeamMachineRequestKind::AccountProfilesDelete
        }
        DaemonRequest::AccountProfilesSetChain { .. } => {
            TeamMachineRequestKind::AccountProfilesSetChain
        }
        DaemonRequest::TerminalInputAckSnapshot { .. } => {
            TeamMachineRequestKind::TerminalInputAckSnapshot
        }
        _ => return None,
    })
}

/// The error for a code-less daemon `Error` answer to a request that shipped with
/// `closeWorkspaceSessionsV1` (`CloseWorkspaceSessions`, `ListCatalogProjects`). A daemon from
/// before them answers a code-less "Malformed request", so only a daemon that does not
/// advertise the capability is `DaemonUpgradeRequired`; a code-less failure from one that does
/// stays an internal error.
fn close_workspace_sessions_capability_error(message: String, advertised: bool) -> IpcError {
    let code = if advertised {
        IpcErrorCode::InternalError
    } else {
        IpcErrorCode::DaemonUpgradeRequired
    };
    IpcError::new(code, message)
}

/// The answer to `CloseWorkspaceSessions`; `advertised` is whether the daemon advertises
/// `closeWorkspaceSessionsV1`. A failure of the request itself carries
/// `CLOSE_WORKSPACE_SESSIONS_FAILED`.
fn close_workspace_sessions_reply(
    response: DaemonResponse,
    advertised: bool,
) -> Result<(), IpcError> {
    match response {
        DaemonResponse::CloseWorkspaceSessionsOk => Ok(()),
        DaemonResponse::Error {
            code: None,
            message,
            ..
        } => Err(close_workspace_sessions_capability_error(
            message, advertised,
        )),
        DaemonResponse::Error { message, .. } => {
            Err(IpcError::new(IpcErrorCode::InternalError, message))
        }
        _ => Err(IpcError::internal("Unexpected daemon response")),
    }
}

/// The answer to a `LayoutGet` that must be current; `advertised` is whether the daemon advertises
/// `layoutCurrentReadV1`. One that does not may answer an SSH project from the copy it keeps, and
/// one that predates layouts answers a code-less "Malformed request".
fn current_layout_reply(
    response: DaemonResponse,
    workspace_id: &str,
    advertised: bool,
) -> Result<Option<crate::remote::machine_protocol::SharedLayout>, IpcError> {
    match response {
        DaemonResponse::LayoutOk { .. }
            if !advertised && ferryx_foundation::ssh_prefix::is_remote(workspace_id) =>
        {
            Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "The running daemon cannot tell whether this layout is current",
            ))
        }
        DaemonResponse::LayoutOk { layout } => Ok(Some(layout)),
        DaemonResponse::Error { code: None, .. } if !advertised => Ok(None),
        DaemonResponse::Error { message, code, .. } => Err(IpcError::new(
            code.map_or(IpcErrorCode::InternalError, |code| {
                IpcErrorCode::from_code_str(&code)
            }),
            message,
        )),
        _ => Err(IpcError::internal("Unexpected daemon response")),
    }
}

pub fn request_type_name(req: &DaemonRequest) -> &'static str {
    match req {
        DaemonRequest::SshPassword { .. } => "sshPassword",
        DaemonRequest::SshTunnelStart { .. } => "sshTunnelStart",
        DaemonRequest::SshTunnelStop { .. } => "sshTunnelStop",
        DaemonRequest::SshTunnelList => "sshTunnelList",
        DaemonRequest::SshTunnelInvalidateHost { .. } => "sshTunnelInvalidateHost",
        DaemonRequest::SshTunnelSpecsSave { .. } => "sshTunnelSpecsSave",
        DaemonRequest::SshTunnelSpecsReset => "sshTunnelSpecsReset",
        DaemonRequest::SshTunnelForgetHost { .. } => "sshTunnelForgetHost",
        DaemonRequest::Handshake { .. } => "handshake",
        DaemonRequest::Ping => "ping",
        DaemonRequest::MachineSessionDetail { .. } => "machineSessionDetail",
        DaemonRequest::MachineSessionMetadata { .. } => "machineSessionMetadata",
        DaemonRequest::RemoteAllocateAttachSession => "remoteAllocateAttachSession",
        DaemonRequest::MachineGateway => "machineGateway",
        DaemonRequest::MachineMetadataSubscribe { .. } => "machineMetadataSubscribe",
        DaemonRequest::RetryRemoteSession { .. } => "retryRemoteSession",
        DaemonRequest::RetryPaneRestore { .. } => "retryPaneRestore",
        DaemonRequest::RemoteSessionDetails { .. } => "remoteSessionDetails",
        DaemonRequest::DetectManualSsh { .. } => "detectManualSsh",
        DaemonRequest::RemoteWrite { .. } => "remoteWrite",
        DaemonRequest::RemoteResize { .. } => "remoteResize",
        DaemonRequest::CreateWorktree { .. } => "createWorktree",
        DaemonRequest::DeleteWorktree { .. } => "deleteWorktree",
        DaemonRequest::RegisterWorkspace { .. } => "registerWorkspace",
        DaemonRequest::LayoutGet { .. } => "layoutGet",
        DaemonRequest::LayoutPut { .. } => "layoutPut",
        DaemonRequest::WorkspaceViewGet { .. } => "workspaceViewGet",
        DaemonRequest::WorkspaceViewPut { .. } => "workspaceViewPut",
        DaemonRequest::SyncDesktopLocalProjects { .. } => "syncDesktopLocalProjects",
        DaemonRequest::ListCatalogProjects => "listCatalogProjects",
        DaemonRequest::SyncDesktopSidebar { .. } => "syncDesktopSidebar",
        DaemonRequest::UnregisterWorkspace { .. } => "unregisterWorkspace",
        DaemonRequest::CloseWorkspaceSessions { .. } => "closeWorkspaceSessions",
        DaemonRequest::Spawn { .. } => "spawn",
        DaemonRequest::SpawnOperationStatus { .. } => "spawnOperationStatus",
        DaemonRequest::CancelSpawnOperation { .. } => "cancelSpawnOperation",
        DaemonRequest::Write { .. } => "write",
        DaemonRequest::PasteWrite { .. } => "pasteWrite",
        DaemonRequest::BeginPaste { .. } => "beginPaste",
        DaemonRequest::CancelPaste { .. } => "cancelPaste",
        DaemonRequest::Resize { .. } => "resize",
        DaemonRequest::Signal { .. } => "signal",
        DaemonRequest::Close { .. } => "close",
        DaemonRequest::Hibernate { .. } => "hibernate",
        DaemonRequest::Suspend { .. } => "suspend",
        DaemonRequest::Resume { .. } => "resume",
        DaemonRequest::ListSessions => "listSessions",
        DaemonRequest::ListSessionSummaries => "listSessionSummaries",
        DaemonRequest::DescribeLiveSessions => "describeLiveSessions",
        DaemonRequest::DirectPathStatus => "directPathStatus",
        DaemonRequest::DescribeSession { .. } => "describeSession",
        DaemonRequest::DiscoverAgentSession { .. } => "discoverAgentSession",
        DaemonRequest::ResetAgentState { .. } => "resetAgentState",
        DaemonRequest::InputOwnershipStatus { .. } => "inputOwnershipStatus",
        DaemonRequest::InputOwnershipTakeover { .. } => "inputOwnershipTakeover",
        DaemonRequest::AcknowledgeAgentOutcome { .. } => "acknowledgeAgentOutcome",
        DaemonRequest::Attach { .. } => "attach",
        DaemonRequest::SaveSession { .. } => "saveSession",
        DaemonRequest::LoadSession => "loadSession",
        DaemonRequest::ClearSession => "clearSession",
        DaemonRequest::RemoteGetStatus => "remoteGetStatus",
        DaemonRequest::GetCapabilities => "getCapabilities",
        DaemonRequest::VaultStatusV1 => "vaultStatusV1",
        DaemonRequest::VaultOwnerV1 { .. } => "vaultOwnerV1",
        DaemonRequest::ResourceUsage => "resourceUsage",
        DaemonRequest::ResourceProcesses { .. } => "resourceProcesses",
        DaemonRequest::KillProcess { .. } => "killProcess",
        DaemonRequest::PermissionsStatus => "permissionsStatus",
        DaemonRequest::RequestPermission { .. } => "requestPermission",
        DaemonRequest::TurnSources { .. } => "turnSources",
        DaemonRequest::AgentPromptGet { .. } => "agentPromptGet",
        DaemonRequest::AgentPromptAnswer { .. } => "agentPromptAnswer",
        DaemonRequest::AgentPromptResolveAmbiguous { .. } => "agentPromptResolveAmbiguous",
        DaemonRequest::PairedHostList => "pairedHostList",
        DaemonRequest::PairedHostReachabilityList => "pairedHostReachabilityList",
        DaemonRequest::PairedHostPlatformList => "pairedHostPlatformList",
        DaemonRequest::PairedHostRouteList => "pairedHostRouteList",
        DaemonRequest::PairedTerminalReattach { .. } => "pairedTerminalReattach",
        DaemonRequest::PairedTerminalAttachFresh { .. } => "pairedTerminalAttachFresh",
        DaemonRequest::PairedTerminalDetach { .. } => "pairedTerminalDetach",
        DaemonRequest::RetryPairedSession { .. } => "retryPairedSession",
        DaemonRequest::PairedRecoveryOutcome { .. } => "pairedRecoveryOutcome",
        DaemonRequest::PairedLoadHistory { .. } => "pairedLoadHistory",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerAudit { .. } => "qaPairedOwnerAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerWaitState { .. } => "qaPairedOwnerWaitState",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerRetry { .. } => "qaPairedOwnerRetry",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedDropLoopbackTransport { .. } => "qaPairedDropLoopbackTransport",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedCancelPendingDial { .. } => "qaPairedCancelPendingDial",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedRouteReceipt { .. } => "qaPairedRouteReceipt",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedColdDescriptor { .. } => "qaPairedColdDescriptor",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedDialAudit { .. } => "qaPairedDialAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedMutation { .. } => "qaPairedMutation",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliveryArmFence { .. } => "qaPairedHostDeliveryArmFence",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliverySealFence { .. } => "qaPairedHostDeliverySealFence",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliveryAudit { .. } => "qaPairedHostDeliveryAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaCreateRemoteSession { .. } => "qaCreateRemoteSession",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerMutation { .. } => "qaRemoteOwnerMutation",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerAudit { .. } => "qaRemoteOwnerAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerWaitState { .. } => "qaRemoteOwnerWaitState",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerWaitRefusals { .. } => "qaRemoteOwnerWaitRefusals",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerReleaseFaultRoute { .. } => "qaRemoteOwnerReleaseFaultRoute",
        DaemonRequest::PairedTerminalDescriptor { .. } => "pairedTerminalDescriptor",
        DaemonRequest::PairedHostOperation { .. } => "pairedHostOperation",
        DaemonRequest::PairedExecAttach { .. } => "pairedExecAttach",
        DaemonRequest::PairedBrowserAttach { .. } => "pairedBrowserAttach",
        DaemonRequest::PairedTcpForwardAttach { .. } => "pairedTcpForwardAttach",
        DaemonRequest::PairedSshAttach { .. } => "pairedSshAttach",
        DaemonRequest::PairedHostRead { .. } => "pairedHostRead",
        DaemonRequest::PairedHostSshRoute { .. } => "pairedHostSshRoute",
        DaemonRequest::SshInstallProgress { .. } => "sshInstallProgress",
        DaemonRequest::PairedHostMigrateLegacy { .. } => "pairedHostMigrateLegacy",
        DaemonRequest::PairedHostRedeemGrant { .. } => "pairedHostRedeemGrant",
        DaemonRequest::PairedHostClientAttachKey => "pairedHostClientAttachKey",
        DaemonRequest::PairedHostReconcile => "pairedHostReconcile",
        DaemonRequest::PairedHostAdoptAccountSession { .. } => "pairedHostAdoptAccountSession",
        DaemonRequest::PairedHostForget { .. } => "pairedHostForget",
        DaemonRequest::PairedHostRevoke { .. } => "pairedHostRevoke",
        DaemonRequest::RemoteIssueSshGrant { .. } => "remoteIssueSshGrant",
        DaemonRequest::RemoteConfigure { .. } => "remoteConfigure",
        DaemonRequest::RemoteListDevices => "remoteListDevices",
        DaemonRequest::RemoteRevokeDevice { .. } => "remoteRevokeDevice",
        DaemonRequest::RemoteListGrants => "remoteListGrants",
        DaemonRequest::RemoteApproveGrant { .. } => "remoteApproveGrant",
        DaemonRequest::RemoteRevokeGrant { .. } => "remoteRevokeGrant",
        DaemonRequest::RemoteSetDevicePermission { .. } => "remoteSetDevicePermission",
        DaemonRequest::RemoteSetActiveSelection { .. } => "remoteSetActiveSelection",
        DaemonRequest::RemoteGetActiveSelection => "remoteGetActiveSelection",
        DaemonRequest::RemoteSetWindowFocused { .. } => "remoteSetWindowFocused",
        DaemonRequest::UpdateDesktopPresence { .. } => "updateDesktopPresence",
        DaemonRequest::SetSessionVisibility { .. } => "setSessionVisibility",
        DaemonRequest::SessionMute { .. } => "sessionMute",
        DaemonRequest::SubscribeRemoteEvents { .. } => "subscribeRemoteEvents",
        DaemonRequest::UpgradeBinary { .. } => "upgradeBinary",
        DaemonRequest::PrepareHandover => "prepareHandover",
        DaemonRequest::TransferSessions { .. } => "transferSessions",
        DaemonRequest::CommitHandover { .. } => "commitHandover",
        DaemonRequest::AbortHandover => "abortHandover",
        DaemonRequest::ReleaseRetainedSession { .. } => "releaseRetainedSession",
        DaemonRequest::UploadClipboardImage { .. } => "uploadClipboardImage",
        DaemonRequest::SubscribeDag { .. } => "subscribeDag",
        DaemonRequest::UnsubscribeDag { .. } => "unsubscribeDag",
        DaemonRequest::Shutdown => "shutdown",
        DaemonRequest::AgentControl { .. } => "agentControl",
        DaemonRequest::AgentControlSettingsGet => "agentControlSettingsGet",
        DaemonRequest::AgentControlSettingsSet { .. } => "agentControlSettingsSet",
        DaemonRequest::AgentControlEnableOwner => "agentControlEnableOwner",
        DaemonRequest::SupervisorGlobalPause { .. } => "supervisorGlobalPause",
        DaemonRequest::SupervisorSettings { .. } => "supervisorSettings",
        DaemonRequest::SupervisorActionUndo { .. } => "supervisorActionUndo",
        DaemonRequest::SupervisorHubStart { .. } => "supervisorHubStart",
        DaemonRequest::SupervisorBots { .. } => "supervisorBots",
        DaemonRequest::GetAgentIntegration => "getAgentIntegration",
        DaemonRequest::SetAgentIntegration { .. } => "setAgentIntegration",
        DaemonRequest::GetScrollbackPersistence => "getScrollbackPersistence",
        DaemonRequest::SetScrollbackPersistence { .. } => "setScrollbackPersistence",
        DaemonRequest::GetAgentGuard => "getAgentGuard",
        DaemonRequest::SetAgentGuard { .. } => "setAgentGuard",
        DaemonRequest::SupervisorDispatch { .. } => "supervisorDispatch",
        DaemonRequest::SupervisorSnapshot { .. } => "supervisorSnapshot",
        DaemonRequest::SupervisorSetPaused { .. } => "supervisorSetPaused",
        DaemonRequest::SupervisorHandOver { .. } => "supervisorHandOver",
        DaemonRequest::SupervisorGoal { .. } => "supervisorGoal",
        DaemonRequest::SupervisorEngine { .. } => "supervisorEngine",
        DaemonRequest::SupervisorMoveHere { .. } => "supervisorMoveHere",
        DaemonRequest::SupervisorChatToken { .. } => "supervisorChatToken",
        DaemonRequest::SupervisorRequestV1 { .. } => "supervisorRequestV1",
        DaemonRequest::SupervisorReadV1 { .. } => "supervisorReadV1",
        DaemonRequest::Mail { .. } => "mail",
        DaemonRequest::MailStatus => "mailStatus",
        DaemonRequest::SubscribeMail => "subscribeMail",
        DaemonRequest::SubscribeGrid { .. } => "subscribeGrid",
        DaemonRequest::SubscribeMailPassive => "subscribeMailPassive",
        DaemonRequest::MailImportLegacy { .. } => "mailImportLegacy",
        DaemonRequest::LaneLifecycle { .. } => "laneLifecycle",
        DaemonRequest::SupervisorConverseV1 { .. } => "supervisorConverseV1",
        DaemonRequest::SupervisorChatV1 { .. } => "supervisorChatV1",
        DaemonRequest::SupervisorSetup { .. } => "supervisorSetup",
        DaemonRequest::RemoteDesktopHostGet => "remoteDesktopHostGet",
        DaemonRequest::RemoteDesktopHostSet { .. } => "remoteDesktopHostSet",
        DaemonRequest::RemoteDesktopHostMicRefresh => "remoteDesktopHostMicRefresh",
        DaemonRequest::RemoteDesktopHostRespond { .. } => "remoteDesktopHostRespond",
        DaemonRequest::RemoteDesktopHostKickAgent => "remoteDesktopHostKickAgent",
        DaemonRequest::RemoteDesktopHostResolveHandoff { .. } => "remoteDesktopHostResolveHandoff",
        DaemonRequest::RemoteDesktopAgent { .. } => "remoteDesktopAgent",
        DaemonRequest::RemoteDesktopShare { .. } => "remoteDesktopShare",
        DaemonRequest::RemoteDesktopLocalPair { .. } => "remoteDesktopLocalPair",
        DaemonRequest::ReferenceChatIdentity => "referenceChatIdentity",
        DaemonRequest::AgentMemoryBlock { .. } => "agentMemoryBlock",
        DaemonRequest::ReferenceChat { .. } => "referenceChat",
        DaemonRequest::ReferenceChatFile { .. } => "referenceChatFile",
        DaemonRequest::Browser { .. } => "browser",
        DaemonRequest::BrowserAgentForward { .. } => "browserAgentForward",
        DaemonRequest::BrowserListAll { .. } => "browserListAll",
        DaemonRequest::BrowserLoginSend { .. } => "browserLoginSend",
        DaemonRequest::BrowserRegistryGet { .. } => "browserRegistryGet",
        DaemonRequest::BrowserRegistryApply { .. } => "browserRegistryApply",
        DaemonRequest::BrowserProfileHandover { .. } => "browserProfileHandover",
        DaemonRequest::BrowserSyncCall { .. } => "browserSyncCall",
        DaemonRequest::BrowserLibraryCall { .. } => "browserLibraryCall",
        DaemonRequest::HostCapabilities { .. } => "hostCapabilities",
        DaemonRequest::AgentGuardRulesGet { .. } => "agentGuardRulesGet",
        DaemonRequest::AgentGuardRulesSet { .. } => "agentGuardRulesSet",
        DaemonRequest::CommitOwnerResolve { .. } => "commitOwnerResolve",
        DaemonRequest::HistorySearchCrossProvider { .. } => "historySearchCrossProvider",
        DaemonRequest::WorkloadWindowAcquire { .. } => "workloadWindowAcquire",
        DaemonRequest::WorkloadWindowRelease { .. } => "workloadWindowRelease",
        DaemonRequest::AccountProfilesList { .. } => "accountProfilesList",
        DaemonRequest::AccountProfilesUpsert { .. } => "accountProfilesUpsert",
        DaemonRequest::AccountProfilesDelete { .. } => "accountProfilesDelete",
        DaemonRequest::AccountProfilesSetChain { .. } => "accountProfilesSetChain",
        DaemonRequest::TerminalInputAckSnapshot { .. } => "terminalInputAckSnapshot",
    }
}

/// The team-machine daemon requests whose `DaemonRequest` arms land together with their
/// handlers. Their wire type, gating capability and retry class are frozen here, so when those
/// arms join `request_is_retry_safe` and `request_type_name` they follow a fixed contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMachineRequestKind {
    AgentGuardRulesGet,
    AgentGuardRulesSet,
    CommitOwnerResolve,
    HistorySearchCrossProvider,
    WorkloadWindowAcquire,
    WorkloadWindowRelease,
    AccountProfilesList,
    AccountProfilesUpsert,
    AccountProfilesDelete,
    AccountProfilesSetChain,
    TerminalInputAckSnapshot,
}

impl TeamMachineRequestKind {
    pub const ALL: [Self; 11] = [
        Self::AgentGuardRulesGet,
        Self::AgentGuardRulesSet,
        Self::CommitOwnerResolve,
        Self::HistorySearchCrossProvider,
        Self::WorkloadWindowAcquire,
        Self::WorkloadWindowRelease,
        Self::AccountProfilesList,
        Self::AccountProfilesUpsert,
        Self::AccountProfilesDelete,
        Self::AccountProfilesSetChain,
        Self::TerminalInputAckSnapshot,
    ];

    /// The `type` tag the request carries on the daemon wire.
    pub fn wire_type(self) -> &'static str {
        match self {
            Self::AgentGuardRulesGet => "agentGuardRulesGet",
            Self::AgentGuardRulesSet => "agentGuardRulesSet",
            Self::CommitOwnerResolve => "commitOwnerResolve",
            Self::HistorySearchCrossProvider => "historySearchCrossProvider",
            Self::WorkloadWindowAcquire => "workloadWindowAcquire",
            Self::WorkloadWindowRelease => "workloadWindowRelease",
            Self::AccountProfilesList => "accountProfilesList",
            Self::AccountProfilesUpsert => "accountProfilesUpsert",
            Self::AccountProfilesDelete => "accountProfilesDelete",
            Self::AccountProfilesSetChain => "accountProfilesSetChain",
            Self::TerminalInputAckSnapshot => "terminalInputAckSnapshot",
        }
    }

    /// The capability a daemon advertises before a client may send the request.
    pub fn capability(self) -> &'static str {
        use crate::daemon::protocol as p;
        match self {
            Self::AgentGuardRulesGet | Self::AgentGuardRulesSet => p::AGENT_GUARD_V1,
            Self::CommitOwnerResolve => p::COMMIT_ATTRIBUTION_V1,
            Self::HistorySearchCrossProvider => p::HISTORY_SEARCH_V1,
            Self::WorkloadWindowAcquire | Self::WorkloadWindowRelease => p::RESOURCE_PRESSURE_V1,
            Self::AccountProfilesList
            | Self::AccountProfilesUpsert
            | Self::AccountProfilesDelete
            | Self::AccountProfilesSetChain => p::ACCOUNT_PROFILES_V1,
            Self::TerminalInputAckSnapshot => p::INPUT_ACK_V1,
        }
    }

    /// Reads answer the same either side of a dropped connection, so they may be resent.
    /// Every write may already be applied when the connection drops and is never resent.
    pub fn is_retry_safe(self) -> bool {
        match self {
            Self::AgentGuardRulesGet
            | Self::CommitOwnerResolve
            | Self::HistorySearchCrossProvider
            | Self::AccountProfilesList
            | Self::TerminalInputAckSnapshot => true,
            Self::AgentGuardRulesSet
            | Self::WorkloadWindowAcquire
            | Self::WorkloadWindowRelease
            | Self::AccountProfilesUpsert
            | Self::AccountProfilesDelete
            | Self::AccountProfilesSetChain => false,
        }
    }
}

#[cfg(test)]
mod team_machine_request_kind_tests {
    use super::TeamMachineRequestKind;

    #[test]
    fn writes_are_never_retry_safe_and_every_kind_is_gated() {
        let writes = [
            TeamMachineRequestKind::AgentGuardRulesSet,
            TeamMachineRequestKind::WorkloadWindowAcquire,
            TeamMachineRequestKind::WorkloadWindowRelease,
            TeamMachineRequestKind::AccountProfilesUpsert,
            TeamMachineRequestKind::AccountProfilesDelete,
            TeamMachineRequestKind::AccountProfilesSetChain,
        ];
        for kind in TeamMachineRequestKind::ALL {
            assert_eq!(kind.is_retry_safe(), !writes.contains(&kind), "{kind:?}");
            assert!(
                crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES.contains(&kind.capability()),
                "{kind:?}"
            );
        }
        let mut types: Vec<_> = TeamMachineRequestKind::ALL
            .iter()
            .map(|kind| kind.wire_type())
            .collect();
        types.sort_unstable();
        types.dedup();
        assert_eq!(
            types.len(),
            TeamMachineRequestKind::ALL.len(),
            "wire types are distinct"
        );
    }

    #[test]
    fn every_kind_names_the_wire_tag_its_request_serializes_with() {
        use crate::daemon::protocol::DaemonRequest as R;
        use crate::daemon::protocol::*;
        let requests = [
            R::AgentGuardRulesGet {
                request: AgentGuardRulesGetReq {
                    request_id: "r".into(),
                    session_id: None,
                },
            },
            R::AgentGuardRulesSet {
                request: AgentGuardRulesSetReq {
                    request_id: "r".into(),
                    rules: Vec::new(),
                    expected_revision: None,
                },
            },
            R::CommitOwnerResolve {
                request: CommitOwnerResolveReq {
                    request_id: "r".into(),
                    repo_id: "ws".into(),
                    commit_sha: "abc".into(),
                },
            },
            R::HistorySearchCrossProvider {
                request: HistorySearchCrossProviderReq {
                    request_id: "r".into(),
                    query: "q".into(),
                    providers: Vec::new(),
                    limit: 1,
                    cursor: None,
                },
            },
            R::WorkloadWindowAcquire {
                request: WorkloadWindowAcquireReq {
                    request_id: "r".into(),
                    workload: "heavy".into(),
                    weight: 1,
                    ttl_ms: 1,
                },
            },
            R::WorkloadWindowRelease {
                request: WorkloadWindowReleaseReq {
                    request_id: "r".into(),
                    window_id: "w".into(),
                },
            },
            R::AccountProfilesList {
                request: AccountProfilesListReq {
                    request_id: "r".into(),
                    provider: None,
                },
            },
            R::AccountProfilesUpsert {
                request: AccountProfilesUpsertReq {
                    request_id: "r".into(),
                    profile: AccountProfile {
                        id: "a".into(),
                        provider: "claude".into(),
                        label: "A".into(),
                        email_hint: None,
                    },
                },
            },
            R::AccountProfilesDelete {
                request: AccountProfilesDeleteReq {
                    request_id: "r".into(),
                    profile_id: "a".into(),
                },
            },
            R::AccountProfilesSetChain {
                request: AccountProfilesSetChainReq {
                    request_id: "r".into(),
                    provider: "claude".into(),
                    chain: Vec::new(),
                },
            },
            R::TerminalInputAckSnapshot {
                key: crate::remote::input_ack::InputStreamKey {
                    client_instance_id: "c".into(),
                    backend_session_id: "s".into(),
                    pty_incarnation: "i".into(),
                    input_epoch: 1,
                },
            },
        ];
        assert_eq!(requests.len(), TeamMachineRequestKind::ALL.len());
        for request in &requests {
            let kind = super::team_machine_kind(request).expect("team-machine request");
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["type"], kind.wire_type(), "{kind:?}");
            assert_eq!(super::request_type_name(request), kind.wire_type());
            assert_eq!(
                super::request_is_retry_safe(request),
                kind.is_retry_safe(),
                "{kind:?}"
            );
            let decoded: DaemonRequest = serde_json::from_value(wire).unwrap();
            assert_eq!(super::team_machine_kind(&decoded), Some(kind));
        }
        assert_eq!(super::team_machine_kind(&R::Ping), None);
    }
}

pub fn ambiguous_delivery_error(req: &DaemonRequest, cause: &IpcError) -> IpcError {
    IpcError::new(
        IpcErrorCode::IoError,
        format!(
            "Daemon request '{}' may have been delivered before the connection failed; refusing automatic retry",
            request_type_name(req)
        ),
    )
    .with_details(json!({
        "type": "ambiguousDelivery",
        "requestType": request_type_name(req),
        "causeCode": cause.code,
        "causeMessage": cause.message,
        // A mail send the reply was lost for keeps running in the daemon; retrying it with the
        // same arguments joins that send (or gets its answer) instead of sending a second copy
        // (`mail_service::send_dedupe_key`).
        "retryJoinsSend": matches!(
            req,
            DaemonRequest::Mail { method, args }
                if crate::daemon::mail_service::send_dedupe_key(method, args).is_some()
        ),
    }))
}

/// Whether a failed daemon request may still have been applied: the daemon itself answered
/// `OPERATION_OUTCOME_UNKNOWN`, or the connection failed after the request was written
/// ([`ambiguous_delivery_error`]). A caller that forwards a mutation reports such a failure as an
/// unknown outcome and never resends it.
pub fn delivery_outcome_unknown(error: &IpcError) -> bool {
    let delivery = error
        .details
        .as_ref()
        .and_then(|details| details.get("type"))
        .and_then(serde_json::Value::as_str);
    error.code == IpcErrorCode::OperationOutcomeUnknown || delivery == Some("ambiguousDelivery")
}

/// The `details.cause` of a pane-chat refusal from this computer's own daemon when it predates
/// the pane-chat forwards (`paneChatForwardV1`).
pub const LOCAL_DAEMON_TOO_OLD_CAUSE: &str = "localDaemonTooOld";

/// This computer's daemon predates the pane-chat forwards. Named by `details.cause`, so the chat
/// pane words it once and offers no Retry: the same daemon answers the same way until it updates.
pub fn local_daemon_too_old_for_chat() -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonUpgradeRequired,
        "The running Ferryx daemon predates chat on paired panes; it works after the daemon restarts",
    )
    .with_details(json!({ "cause": LOCAL_DAEMON_TOO_OLD_CAUSE }))
}

fn daemon_socket_trust_error(message: String) -> IpcError {
    IpcError::new(
        IpcErrorCode::IoError,
        format!("Refusing untrusted daemon socket: {message}"),
    )
    .with_details(json!({
        "type": "daemonSocketTrustValidation",
    }))
}

pub fn daemon_protocol_mismatch_error(expected_version: u32, received_version: u32) -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonProtocolMismatch,
        "Ferryx daemon protocol version mismatch",
    )
    .with_details(json!({
        "expectedVersion": expected_version,
        "receivedVersion": received_version,
    }))
}

fn split_transport_error(
    mut error: IpcError,
    identity: Option<&SplitIdentity>,
    stage: &str,
    delivery: SplitDelivery,
) -> IpcError {
    let mut details = error.details.take().unwrap_or_else(|| json!({}));
    if !details.is_object() {
        details = json!({"causeDetails": details});
    }
    details["stage"] = json!(stage);
    details["delivery"] = json!(delivery);
    // A transport failure never proves an operation absent or a child dead.
    if details.get("operationState").is_none() {
        details["operationState"] = json!("unknown");
    }
    if let Some(identity) = identity {
        details["requestId"] = json!(identity.request_id);
        details["originEpoch"] = json!(identity.origin_epoch);
    }
    error.with_details(details)
}

pub async fn split_until<T>(
    deadline: tokio::time::Instant,
    identity: Option<&SplitIdentity>,
    stage: &str,
    delivery: SplitDelivery,
    future: impl std::future::Future<Output = Result<T, IpcError>>,
) -> Result<T, IpcError> {
    // timeout_at polls a ready future before its timer. Explicitly prevent an
    // already-expired attempt from writing even on a writable socket.
    if tokio::time::Instant::now() >= deadline {
        return Err(split_transport_error(
            IpcError::new(
                IpcErrorCode::SpawnAttemptTimeout,
                "Split attempt deadline elapsed",
            ),
            identity,
            stage,
            delivery,
        ));
    }
    match tokio::time::timeout_at(deadline, future).await {
        Ok(result) => {
            result.map_err(|error| split_transport_error(error, identity, stage, delivery))
        }
        Err(_) => Err(split_transport_error(
            IpcError::new(
                IpcErrorCode::SpawnAttemptTimeout,
                "Split attempt deadline elapsed",
            ),
            identity,
            stage,
            delivery,
        )),
    }
}

/// Every await uses the original deadline. The caller owns and drops the whole
/// connection on error/cancellation; a partial line must never return to a pool.
pub async fn split_exchange_until<R, W>(
    reader: &mut R,
    writer: &mut W,
    request: &DaemonRequest,
    identity: Option<&SplitIdentity>,
    deadline: tokio::time::Instant,
    handshake: bool,
) -> Result<DaemonResponse, IpcError>
where
    R: AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(request).map_err(|error| {
        split_transport_error(
            IpcError::new(IpcErrorCode::ParseError, error.to_string()),
            identity,
            "serialize",
            SplitDelivery::NotSent,
        )
    })?;
    bytes.push(b'\n');
    // Before polling write_all there can be no delivery. Once polled, an
    // unknown prefix may reach the peer, including the complete request.
    split_until(
        deadline,
        identity,
        "beforeWrite",
        SplitDelivery::NotSent,
        async { Ok(()) },
    )
    .await?;
    let delivery = if handshake {
        SplitDelivery::NotSent
    } else {
        SplitDelivery::Ambiguous
    };
    split_until(
        deadline,
        identity,
        if handshake { "handshakeWrite" } else { "write" },
        delivery,
        async {
            writer
                .write_all(&bytes)
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        },
    )
    .await?;
    split_until(
        deadline,
        identity,
        if handshake { "handshakeFlush" } else { "flush" },
        delivery,
        async {
            writer
                .flush()
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        },
    )
    .await?;
    let mut line = String::new();
    split_until(
        deadline,
        identity,
        if handshake { "handshakeRead" } else { "read" },
        delivery,
        async {
            let count = reader
                .read_line(&mut line)
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            if count == 0 || !line.ends_with('\n') {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Daemon disconnected before a complete response",
                ));
            }
            serde_json::from_str(&line)
                .map_err(|error| IpcError::new(IpcErrorCode::ParseError, error.to_string()))
        },
    )
    .await
}

/// The two directions of [`DaemonClient::attach_paired_browser`]. An incoming message is a kind
/// byte (`0x01` binary, `0x02` text) followed by its payload.
/// A live raw byte stream attached to a paired host's TCP forward (`PairedTcpForwardAttach`).
/// Keeps `BufReader<OwnedReadHalf>` intact via `tokio::io::join` so any bytes buffered past the
/// handshake's trailing newline are never dropped.
pub type PairedTcpForwardStream = tokio::io::Join<BufReader<OwnedReadHalf>, OwnedWriteHalf>;

pub struct PairedBrowserMessages {
    pub outgoing: mpsc::Sender<String>,
    pub incoming: mpsc::Receiver<Vec<u8>>,
}

pub struct ActiveConnection {
    pub reader: BufReader<OwnedReadHalf>,
    pub writer: OwnedWriteHalf,
    pub capabilities: Vec<String>,
}

/// Default budget for one daemon request/response exchange.
const DEFAULT_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Budget for one mail method; see `request_timeout`.
const MAIL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Budget for a mutating supervisor goal action. An approve waits in `send_confirmed` for the
/// pane to start the turn (up to the 120s turn-start maximum), so the client must outlast it
/// and let the daemon report the outcome. Matches the CLI's `GOAL_CLI_TIMEOUT`.
const SUPERVISOR_GOAL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
const REMOTE_DESKTOP_SET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// An owner vault operation blocks on OS presence (the broker's approval and presence budgets
/// are 120 s), so the default 15 s would abandon a confirmation the owner is still answering.
const VAULT_OWNER_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);
/// Outlasts the reference input queue's 45 s submit deadline so the daemon reports the outcome.
const REFERENCE_CHAT_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// `ssh::daemon_route::route`: two probes, a Ferryx install (installer 180 s, then `service
/// install` up to 70 s), and the SSH pairing handshake. Outlasts them so the daemon answers.
const SSH_DAEMON_ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(420);
/// A forwarded chat file runs two paired exchanges, the owner's capability document and then the
/// file itself, each bounded by `VAULT_SYNC_REQUEST_TIMEOUT`. The client outlasts both, so the
/// daemon's answer always arrives first: the owner's own reply, or `OPERATION_OUTCOME_UNKNOWN`
/// when a dispatched upload's exchange ran out of time or lost its pairing generation mid-flight.
const REFERENCE_CHAT_FILE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    crate::paired_host::client::VAULT_SYNC_REQUEST_TIMEOUT.as_secs() * 2 + 15,
);
/// A layout long-poll parks for 25 s in the daemon; the reply must outlast that park.
const LAYOUT_LONG_POLL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

fn carries_launch_profile(request: &DaemonRequest) -> bool {
    use crate::daemon::protocol::TerminalStartup;
    matches!(
        request,
        DaemonRequest::Spawn {
            startup: Some(
                TerminalStartup::AgentLaunch {
                    profile: Some(_),
                    ..
                } | TerminalStartup::AgentResume {
                    profile: Some(_),
                    ..
                }
            ),
            ..
        } | DaemonRequest::AgentControl {
            request: ferryx_agent_control_proto::AgentControlOp::Spawn {
                profile: Some(_),
                ..
            },
            ..
        }
    )
}

/// Whether the daemon answers only after a model turn or an equally long supervisor action: the
/// requests of the supervisor-goal and setup-run timeout classes that change something.
fn answered_after_a_turn(request: &DaemonRequest) -> bool {
    use crate::daemon::protocol::{SupervisorBotsAction, SupervisorSetupAction};
    match request {
        DaemonRequest::SupervisorConverseV1 { .. }
        | DaemonRequest::SupervisorRequestV1 { .. }
        | DaemonRequest::SupervisorMoveHere { .. } => true,
        DaemonRequest::SupervisorGoal { request, .. } => request.mutates(),
        DaemonRequest::SupervisorSetup {
            request: SupervisorSetupAction::Run { .. },
            ..
        } => true,
        DaemonRequest::SupervisorBots {
            request: SupervisorBotsAction::Forward { request, .. },
        } => answered_after_a_turn(request),
        DaemonRequest::SupervisorBots { request } => !matches!(request, SupervisorBotsAction::List),
        _ => false,
    }
}

/// Whether the daemon holds the request until a pane changes or the request's own `timeout_ms`
/// ends (an agent-control wait): it runs on its own connection, and the client outlasts that
/// timeout (C1-10).
fn parks_until_its_timeout(request: &DaemonRequest) -> bool {
    wait_timeout_ms(request).is_some()
}

fn wait_timeout_ms(request: &DaemonRequest) -> Option<u64> {
    use ferryx_agent_control_proto::AgentControlOp;
    match request {
        DaemonRequest::AgentControl {
            host_id: None,
            request:
                AgentControlOp::Wait { timeout_ms, .. } | AgentControlOp::WaitMulti { timeout_ms, .. },
            ..
        } => Some(*timeout_ms),
        _ => None,
    }
}

/// What the client adds to a wait's own timeout so the daemon's answer always arrives first.
const WAIT_REQUEST_SLACK_MS: u64 = 15_000;

pub fn request_timeout(request: &DaemonRequest) -> std::time::Duration {
    if let Some(timeout_ms) = wait_timeout_ms(request) {
        return std::time::Duration::from_millis(
            timeout_ms
                .min(ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                .saturating_add(WAIT_REQUEST_SLACK_MS),
        )
        .max(DEFAULT_REQUEST_TIMEOUT);
    }
    match request {
        DaemonRequest::SupervisorGoal { request, .. } if request.mutates() => {
            SUPERVISOR_GOAL_REQUEST_TIMEOUT
        }
        // A cancel stops the worker's pane before it answers.
        DaemonRequest::SupervisorRequestV1 { .. } | DaemonRequest::SupervisorConverseV1 { .. } => {
            SUPERVISOR_GOAL_REQUEST_TIMEOUT
        }
        DaemonRequest::SupervisorChatV1 { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // A stop or answer for a paired computer's pane runs the paired mutation: capabilities,
        // journal and the mutation itself. A flat 15 s would call a slow success outcome-unknown.
        DaemonRequest::AgentControl {
            host_id: Some(_),
            request:
                ferryx_agent_control_proto::AgentControlOp::Stop { .. }
                | ferryx_agent_control_proto::AgentControlOp::Answer { .. }
                | ferryx_agent_control_proto::AgentControlOp::Spawn { .. },
            ..
        } => DaemonClient::<()>::PAIRED_MUTATION_OUTER_TIMEOUT,
        // A delivery waits for the pane to be ready, the input queue's submit, then the turn
        // start; the flat 15 s would call a delivery still waiting on its pane outcome-unknown.
        // The same budget the paired path uses, so the daemon always answers first.
        DaemonRequest::AgentControl {
            request: ferryx_agent_control_proto::AgentControlOp::Deliver { .. },
            ..
        } => DaemonClient::<()>::outer_deadline_for_request(request),
        // A queued send to a local pane answers after its first dispatch: the ready wait, the
        // delivery's own ready wait, the submit and the turn start (measured 20.2 s for an idle
        // maho pane). Under the flat 15 s the hub settled such a message as outcome-unknown while
        // the daemon was still typing it.
        DaemonRequest::AgentControl {
            host_id: None,
            request: ferryx_agent_control_proto::AgentControlOp::ScheduledSend(_),
            ..
        } => {
            ferryx_agent_control_proto::delivery::PANE_READY_WAIT * 2
                + ferryx_agent_control_proto::delivery::observe_deadline(0)
                + std::time::Duration::from_millis(
                    crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS,
                )
                + DEFAULT_REQUEST_TIMEOUT
        }
        // A move waits for the holder's final checkpoint, its transfer and the import.
        DaemonRequest::SupervisorMoveHere { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // A host stops one hub and opens another; a move also transfers a checkpoint.
        // A forwarded request waits as long as the request it wraps.
        DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Forward { request, .. },
        } => request_timeout(request).max(SUPERVISOR_GOAL_REQUEST_TIMEOUT),
        DaemonRequest::SupervisorBots { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // Setup run can host the owner-memory import turn in the same exchange (a live Ready
        // engine seeds before answering), and an import turn is a full model turn: the todo12
        // probes measured 12-25 s per turn on an idle engine, and a 15 s budget cut the first
        // import off mid-turn. The hub aborts that turn when this client hangs up, which left the
        // durable ingest session in waiting_human/interrupted_run and every later prompt timed
        // out (todo12 root cause). 180 s is the budget the other long supervisor actions use:
        // ~7x the measured import turn, still under the hub's own turn ceiling.
        DaemonRequest::SupervisorSetup {
            request: crate::daemon::protocol::SupervisorSetupAction::Run { .. },
            ..
        } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // Turning the remote desktop host on probes capture and binds; the host bounds that at 30 s.
        DaemonRequest::RemoteDesktopHostSet { .. }
        | DaemonRequest::RemoteDesktopLocalPair { .. } => REMOTE_DESKTOP_SET_TIMEOUT,
        DaemonRequest::RemoteDesktopAgent { .. } | DaemonRequest::RemoteDesktopShare { .. } => {
            DaemonClient::<()>::PAIRED_MUTATION_OUTER_TIMEOUT
        }
        DaemonRequest::ReferenceChat { .. } => REFERENCE_CHAT_REQUEST_TIMEOUT,
        DaemonRequest::ReferenceChatFile { .. } => REFERENCE_CHAT_FILE_REQUEST_TIMEOUT,
        // A mail method can be an SMTP send (lettre's own 10 s connect plus the DATA phase), an
        // IMAP round trip with an OAuth refresh, a full-folder sync or an AI call.
        DaemonRequest::Mail { .. } | DaemonRequest::MailImportLegacy { .. } => MAIL_REQUEST_TIMEOUT,
        // Presence confirmation runs inside the broker, so this outlasts it.
        DaemonRequest::VaultOwnerV1 { .. } | DaemonRequest::BrowserLoginSend { .. } => {
            VAULT_OWNER_REQUEST_TIMEOUT
        }
        DaemonRequest::LayoutGet {
            after_revision: Some(_),
            ..
        }
        | DaemonRequest::WorkspaceViewGet {
            after_revision: Some(_),
            ..
        } => LAYOUT_LONG_POLL_REQUEST_TIMEOUT,
        // A forwarded command runs capabilities, journal and the command on the host, and a
        // `wait` command parks there until its condition or timeout: the 15 s default would
        // report a live command as failed while the host still applies it.
        DaemonRequest::Browser {
            host_id: Some(_), ..
        }
        | DaemonRequest::BrowserAgentForward { .. } => {
            DaemonClient::<()>::PAIRED_MUTATION_OUTER_TIMEOUT
        }
        DaemonRequest::BrowserListAll { .. } => DaemonClient::<()>::PAIRED_QUERY_OUTER_TIMEOUT,
        DaemonRequest::HostCapabilities { .. } => DaemonClient::<()>::PAIRED_QUERY_OUTER_TIMEOUT,
        // Routing an SSH host, alone or inside a new SSH pane's spawn, may install Ferryx there
        // first: see `SSH_DAEMON_ROUTE_TIMEOUT`.
        DaemonRequest::PairedHostSshRoute { .. } => SSH_DAEMON_ROUTE_TIMEOUT,
        DaemonRequest::Spawn { workspace_id, .. } if workspace_id.starts_with("ssh:") => {
            SSH_DAEMON_ROUTE_TIMEOUT
        }
        _ => DEFAULT_REQUEST_TIMEOUT,
    }
}

impl ActiveConnection {
    fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    fn needs_capability_fallback(&self, required: &str) -> bool {
        !self.has_capability(required) && !self.has_capability(HANDSHAKE_FULL_CAPABILITIES_V1)
    }

    fn merge_capabilities(&mut self, fetched: Vec<String>) {
        for capability in fetched {
            if !self.has_capability(&capability) {
                self.capabilities.push(capability);
            }
        }
        if !self.has_capability(HANDSHAKE_FULL_CAPABILITIES_V1) {
            self.capabilities
                .push(HANDSHAKE_FULL_CAPABILITIES_V1.to_string());
        }
    }

    pub async fn request(
        &mut self,
        req: &DaemonRequest,
    ) -> Result<DaemonResponse, RequestAttemptError> {
        self.request_with_timeout(req, request_timeout(req)).await
    }

    async fn request_with_timeout(
        &mut self,
        req: &DaemonRequest,
        timeout: std::time::Duration,
    ) -> Result<DaemonResponse, RequestAttemptError> {
        let mut req_json = serde_json::to_string(req).map_err(|e| {
            RequestAttemptError::not_delivered(IpcError::new(
                IpcErrorCode::ParseError,
                format!("Request serialization failed: {e}"),
            ))
        })?;
        req_json.push('\n');
        let mut sent = 0;
        while sent < req_json.len() {
            match self.writer.write(&req_json.as_bytes()[sent..]).await {
                Ok(0) => {
                    let error = IpcError::new(IpcErrorCode::IoError, "Request write returned zero");
                    return Err(if sent == 0 {
                        RequestAttemptError::not_delivered(error)
                    } else {
                        RequestAttemptError::ambiguous(error)
                    });
                }
                Ok(count) => sent += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let error = IpcError::new(
                        IpcErrorCode::IoError,
                        format!("Request write failed: {error}"),
                    );
                    return Err(if sent == 0 {
                        RequestAttemptError::not_delivered(error)
                    } else {
                        RequestAttemptError::ambiguous(error)
                    });
                }
            }
        }
        self.writer
            .flush()
            .await
            .map_err(|e| RequestAttemptError::from_send_error(e, "flush"))?;
        // A daemon that never answers must not hold the shared connection mutex
        // forever: without a response timeout, one stalled handler on the daemon
        // silently deadlocks every subsequent terminal request in this process.
        let mut line = String::new();
        let read_result = tokio::time::timeout(timeout, self.reader.read_line(&mut line)).await;
        let bytes_read = match read_result {
            Err(_) => {
                return Err(RequestAttemptError::ambiguous(IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Timed out waiting for daemon response ({timeout:?})"),
                )))
            }
            Ok(result) => result.map_err(|e| {
                let error =
                    IpcError::new(IpcErrorCode::IoError, format!("Response read failed: {e}"));
                if line.is_empty() && e.kind() == std::io::ErrorKind::ConnectionReset {
                    RequestAttemptError::peer_closed(error)
                } else {
                    RequestAttemptError::ambiguous(error)
                }
            })?,
        };
        if bytes_read == 0 {
            return Err(RequestAttemptError::peer_closed(IpcError::new(
                IpcErrorCode::IoError,
                "Connection closed by daemon (EOF)",
            )));
        }
        if line.trim().is_empty() {
            return Err(RequestAttemptError::ambiguous(IpcError::new(
                IpcErrorCode::IoError,
                "Connection closed by daemon (EOF)",
            )));
        }

        let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            RequestAttemptError::ambiguous(IpcError::new(
                IpcErrorCode::ParseError,
                format!("Response parse failed: {e}"),
            ))
        })?;

        Ok(resp)
    }
}

/// Forwards one attach stream, decoded in the framing its `AttachOk` acknowledged, until the
/// daemon closes it, the receiver is dropped, or the session exits. The attach asked for its
/// history once, so a lag replay's flat history is rebuilt from its segments here.
fn spawn_attach_stream_reader(
    mut reader: BufReader<OwnedReadHalf>,
    write_half: OwnedWriteHalf,
    session_id: String,
    binary: bool,
) -> (
    mpsc::Receiver<DaemonStreamMessage<'static>>,
    tokio::task::JoinHandle<()>,
) {
    use crate::daemon::protocol::{DaemonStreamDecoder, DaemonStreamRead};
    let (tx, rx) = mpsc::channel(256);
    let task = ferryx_foundation::task::spawn(async move {
        let _keepalive = write_half;
        let mut decoder = DaemonStreamDecoder::new(binary, session_id);
        loop {
            let read = tokio::select! {
                biased;
                _ = tx.closed() => break,
                read = decoder.read(&mut reader) => read,
            };
            match read {
                Ok(DaemonStreamRead::Message(mut msg)) => {
                    if let DaemonStreamMessage::Lagged {
                        history, segments, ..
                    } = &mut msg
                    {
                        restore_segmented_history(history, segments);
                    }
                    let is_exit = matches!(msg, DaemonStreamMessage::Exit { .. });
                    if tx.send(msg).await.is_err() || is_exit {
                        break;
                    }
                }
                Ok(DaemonStreamRead::Unrecognized) => {}
                Ok(DaemonStreamRead::End) | Err(_) => break,
            }
        }
    });
    (rx, task)
}

/// Pure function determining whether a daemon self-upgrade should be requested.
///
/// Returns `true` only when this binary is strictly NEWER than the running daemon:
/// 1. `daemon_version` is provided and orders BEFORE `own_version` (CalVer package date version).
/// 2. Or, for legacy daemons without version metadata, fallback to `own_mtime > daemon_mtime`.
///
/// The comparison is deliberately asymmetric. A symmetric `!=` made an OLDER client reconnecting
/// to a NEWER daemon request a downgrade, which produced a second handover hop moments after the
/// first and destroyed sessions the first hop had not finished adopting.
pub fn should_request_upgrade(
    daemon_version: Option<&str>,
    own_version: &str,
    daemon_mtime: Option<u64>,
    own_mtime: Option<u64>,
) -> bool {
    if let Some(daemon_ver) = daemon_version {
        return match compare_calver(own_version, daemon_ver) {
            Some(std::cmp::Ordering::Greater) => true,
            Some(_) => false,
            // Unparseable on either side: the strings cannot say which build is newer, and
            // inequality alone would let an older GUI hand a newer daemon's sessions down to its
            // own binary. Only a strictly newer binary on disk may upgrade.
            None => matches!((daemon_mtime, own_mtime), (Some(daemon), Some(own)) if own > daemon),
        };
    }
    match (daemon_mtime, own_mtime) {
        (Some(daemon), Some(own)) => own > daemon,
        _ => false,
    }
}

/// Waits before each new RequestUpgrade after a candidate reported the predecessor's HANDOVER_BUSY
/// commit refusal. The predecessor (any version since control-v1, 2026.1213.1 included) refuses a
/// commit while a request it admitted before the commit gate closed is still running after 5 s;

/// The error a daemon `Error` reply to a local write or resize is reported as. The daemon's code
/// is kept; a HANDOVER_BUSY refusal is marked retryable with nothing written.
fn local_control_error(message: String, code: Option<String>) -> IpcError {
    match code.as_deref() {
        Some(crate::daemon::handover::HANDOVER_BUSY) => IpcError::new(
            IpcErrorCode::from_code_str(crate::daemon::handover::HANDOVER_BUSY),
            message,
        )
        .with_details(json!({ "inputWritten": false, "kind": "busy" })),
        Some(code) => IpcError::new(IpcErrorCode::from_code_str(code), message),
        None => IpcError::new(IpcErrorCode::InternalError, message),
    }
}

fn is_handover_busy(response: &DaemonResponse) -> bool {
    matches!(
        response,
        DaemonResponse::Error { code: Some(code), .. } if code == crate::daemon::handover::HANDOVER_BUSY
    )
}

/// Orders two CalVer strings (`YYYY.MDD.N`) numerically per dot-separated component.
/// Returns `None` when either side is not fully numeric, so callers can pick their own fallback.
pub fn compare_calver(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let parse = |value: &str| -> Option<Vec<u64>> {
        value
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect()
    };
    let (left_parts, right_parts) = (parse(left)?, parse(right)?);
    let width = left_parts.len().max(right_parts.len());
    for index in 0..width {
        let l = left_parts.get(index).copied().unwrap_or(0);
        let r = right_parts.get(index).copied().unwrap_or(0);
        if l != r {
            return Some(l.cmp(&r));
        }
    }
    Some(std::cmp::Ordering::Equal)
}

pub fn parse_attach_error_response(
    message: String,
    code: Option<String>,
    details: Option<serde_json::Value>,
    session_id: &str,
) -> IpcError {
    if let Some(ref c) = code {
        if c == "SESSION_NOT_FOUND" {
            let details = details.unwrap_or_else(|| {
                serde_json::json!({
                    "source": "daemon_attach",
                    "kind": "session_not_found",
                    "sessionId": session_id,
                })
            });
            return IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(details);
        } else {
            let ipc_code = IpcErrorCode::from_code_str(c);
            let mut err = IpcError::new(ipc_code, message);
            if let Some(d) = details {
                err = err.with_details(d);
            }
            return err;
        }
    }

    // Backward tolerance: older daemons without structured wire error responses
    // fall back to matching legacy string prefixes. Kept strictly for backward
    // compatibility with unversioned daemons.
    let is_session_not_found = (message
        .strip_prefix("Session '")
        .and_then(|m| m.strip_suffix("' not found"))
        .is_some_and(|id| id == session_id))
        || (message
            .strip_prefix("PTY session '")
            .and_then(|m| m.strip_suffix("' not found"))
            .is_some_and(|id| id == session_id));

    if is_session_not_found {
        IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(serde_json::json!({
            "source": "daemon_attach",
            "kind": "session_not_found",
            "sessionId": session_id,
        }))
    } else {
        IpcError::new(IpcErrorCode::InternalError, message)
    }
}

pub struct ClientQueuePermits {
    pub allocated_entries: usize,
    pub allocated_bytes: usize,
}

const CLIENT_MAX_PENDING_OPERATIONS: usize = 17;
const CLIENT_MAX_PENDING_BYTES: usize = 256 * 1024;

pub struct RemoteSessionSlot {
    pub connection: Mutex<Option<ActiveConnection>>,
    pub permits: parking_lot::Mutex<ClientQueuePermits>,
    pub active_refs: std::sync::atomic::AtomicUsize,
    pub closed: std::sync::atomic::AtomicBool,
}

pub struct LocalSessionSlot {
    pub connection: Mutex<Option<ActiveConnection>>,
    pub active_refs: std::sync::atomic::AtomicUsize,
    pub closed: std::sync::atomic::AtomicBool,
}

const SPAWN_CONNECTION_POOL_SIZE: usize = 6;
pub const REQUEST_CONNECTION_POOL_SIZE: usize = 8;

pub struct ConnectionPool {
    pub permits: tokio::sync::Semaphore,
    pub idle: parking_lot::Mutex<Vec<ActiveConnection>>,
    pub generation: std::sync::atomic::AtomicU64,
    max_idle: usize,
}

pub type SpawnConnectionPool = ConnectionPool;

impl ConnectionPool {
    pub fn new(capacity: usize) -> Self {
        Self {
            permits: tokio::sync::Semaphore::new(capacity),
            idle: parking_lot::Mutex::new(Vec::new()),
            generation: std::sync::atomic::AtomicU64::new(0),
            max_idle: capacity,
        }
    }

    pub fn current_generation(&self) -> u64 {
        let _guard = self.idle.lock();
        self.generation.load(Ordering::Acquire)
    }

    fn take_idle(&self) -> (Option<ActiveConnection>, u64) {
        let mut idle = self.idle.lock();
        let generation = self.generation.load(Ordering::Acquire);
        (idle.pop(), generation)
    }

    pub fn put_idle(&self, conn: ActiveConnection, checkout_generation: u64) {
        let mut idle = self.idle.lock();
        if self.generation.load(Ordering::Acquire) == checkout_generation
            && idle.len() < self.max_idle
        {
            idle.push(conn);
        }
    }

    pub fn clear(&self) {
        let mut idle = self.idle.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        idle.clear();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn idle_len(&self) -> usize {
        self.idle.lock().len()
    }
}

/// A daemon epoch and the capability set its handshake advertised.
type EpochCapabilities = (u64, Vec<String>);

/// How long a local write or resize refused with HANDOVER_BUSY is retried. The refusal is given
/// only while a handover commit is decided, and nothing was written. The commit may hold that
/// gate for its whole in-flight drain, so a shorter budget would fail keystrokes the commit
/// would have let through.
pub const HANDOVER_BUSY_RETRY_BUDGET: Duration =
    crate::daemon::handover::COMMIT_DRAIN_DEADLINE.saturating_add(Duration::from_secs(1));

/// What only a process that may own the daemon supplies: starting one, explaining a silent or
/// busy one, and upgrading a stale one. The backend implements it and names its client
/// `DaemonClient<ServerLifecycle>`.
pub trait DaemonLifecycle: Clone + Send + Sync + Sized + 'static {
    /// Connects to the owner daemon, starting one when none exists.
    fn connect_or_spawn(
        client: &DaemonClient<Self>,
    ) -> impl Future<Output = Result<DaemonStream, IpcError>> + Send;
    /// The error for an owner that accepted the connection and sent no handshake frame.
    fn classify_silent_handshake(socket_path: &Path) -> impl Future<Output = IpcError> + Send;
    /// Records a DAEMON_BUSY outcome for the QA runner.
    fn report_daemon_busy(error: &IpcError) -> impl Future<Output = ()> + Send;
    /// The error for an owner speaking another data protocol, after asking it to make way.
    fn enter_update_pending(
        client: &DaemonClient<Self>,
        running_version: Option<String>,
    ) -> impl Future<Output = IpcError> + Send;
    /// Asks a daemon older than this build to hand over to it.
    fn trigger_upgrade_if_stale(
        client: &DaemonClient<Self>,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    );
}

/// Connect-only lifecycle: connects to an existing daemon socket without spawning or upgrading.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConnectOnlyLifecycle;

impl DaemonLifecycle for ConnectOnlyLifecycle {
    async fn connect_or_spawn(client: &DaemonClient<Self>) -> Result<DaemonStream, IpcError> {
        if let Some(wait) = client.existing_only {
            return client.wait_for_existing_daemon(wait).await;
        }
        match DaemonClient::<Self>::connect_socket(&client.socket_path).await {
            Ok(stream) => Ok(stream),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(IpcError::new(
                    IpcErrorCode::DaemonAccessDenied,
                    EXISTING_ONLY_ACCESS_DENIED_MESSAGE,
                ))
            }
            Err(error) => Err(IpcError::new(IpcErrorCode::IoError, error.to_string())),
        }
    }
    async fn classify_silent_handshake(_socket_path: &Path) -> IpcError {
        IpcError::new(IpcErrorCode::Timeout, "Handshake timed out")
    }
    async fn report_daemon_busy(_error: &IpcError) {}
    async fn enter_update_pending(
        _client: &DaemonClient<Self>,
        _running_version: Option<String>,
    ) -> IpcError {
        IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "Daemon protocol upgrade required",
        )
    }
    fn trigger_upgrade_if_stale(
        _client: &DaemonClient<Self>,
        _daemon_version: Option<String>,
        _daemon_mtime_ms: Option<u64>,
    ) {
    }
}

pub type BoxLifecycleFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Object-safe bridge allowing higher crates to use `DaemonClient<RegisteredLifecycle>` while the
/// binary registers `ServerLifecycle` at startup (falling back to `ConnectOnlyLifecycle` in unit
/// tests).
pub trait DynDaemonLifecycle: Send + Sync + 'static {
    fn connect_or_spawn<'a>(
        &'a self,
        client: &'a DaemonClient<RegisteredLifecycle>,
    ) -> BoxLifecycleFuture<'a, Result<DaemonStream, IpcError>>;
    fn classify_silent_handshake<'a>(
        &'a self,
        socket_path: &'a Path,
    ) -> BoxLifecycleFuture<'a, IpcError>;
    fn report_daemon_busy<'a>(&'a self, error: &'a IpcError) -> BoxLifecycleFuture<'a, ()>;
    fn enter_update_pending<'a>(
        &'a self,
        client: &'a DaemonClient<RegisteredLifecycle>,
        running_version: Option<String>,
    ) -> BoxLifecycleFuture<'a, IpcError>;
    fn trigger_upgrade_if_stale(
        &self,
        client: &DaemonClient<RegisteredLifecycle>,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    );
}

static REGISTERED_LIFECYCLE: std::sync::OnceLock<Arc<dyn DynDaemonLifecycle>> =
    std::sync::OnceLock::new();

pub fn register_daemon_lifecycle(lifecycle: Arc<dyn DynDaemonLifecycle>) {
    let _ = REGISTERED_LIFECYCLE.set(lifecycle);
}

/// Lifecycle that delegates to the process-registered `DynDaemonLifecycle` when installed, or
/// falls back to `ConnectOnlyLifecycle`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RegisteredLifecycle;

impl DaemonLifecycle for RegisteredLifecycle {
    async fn connect_or_spawn(client: &DaemonClient<Self>) -> Result<DaemonStream, IpcError> {
        if let Some(reg) = REGISTERED_LIFECYCLE.get() {
            reg.connect_or_spawn(client).await
        } else {
            ConnectOnlyLifecycle::connect_or_spawn(&client.with_lifecycle()).await
        }
    }
    async fn classify_silent_handshake(socket_path: &Path) -> IpcError {
        if let Some(reg) = REGISTERED_LIFECYCLE.get() {
            reg.classify_silent_handshake(socket_path).await
        } else {
            ConnectOnlyLifecycle::classify_silent_handshake(socket_path).await
        }
    }
    async fn report_daemon_busy(error: &IpcError) {
        if let Some(reg) = REGISTERED_LIFECYCLE.get() {
            reg.report_daemon_busy(error).await
        } else {
            ConnectOnlyLifecycle::report_daemon_busy(error).await
        }
    }
    async fn enter_update_pending(
        client: &DaemonClient<Self>,
        running_version: Option<String>,
    ) -> IpcError {
        if let Some(reg) = REGISTERED_LIFECYCLE.get() {
            reg.enter_update_pending(client, running_version).await
        } else {
            ConnectOnlyLifecycle::enter_update_pending(&client.with_lifecycle(), running_version)
                .await
        }
    }
    fn trigger_upgrade_if_stale(
        client: &DaemonClient<Self>,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    ) {
        if let Some(reg) = REGISTERED_LIFECYCLE.get() {
            reg.trigger_upgrade_if_stale(client, daemon_version, daemon_mtime_ms);
        } else {
            ConnectOnlyLifecycle::trigger_upgrade_if_stale(
                &client.with_lifecycle(),
                daemon_version,
                daemon_mtime_ms,
            );
        }
    }
}

#[derive(Clone)]
pub struct DaemonClient<L> {
    pub socket_path: PathBuf,
    pub connection: Arc<Mutex<Option<ActiveConnection>>>,
    /// Bounded pool of general request connections so concurrent RPCs execute in parallel
    /// without head-of-line blocking behind slow requests on `connection`.
    pub request_connections: Arc<ConnectionPool>,
    pub interactive_connection: Arc<Mutex<Option<ActiveConnection>>>,
    /// Bounded pool of spawn-only connections so concurrent terminal spawns (such as
    /// `cmd_terminal_spawn_batch`) execute in parallel without queuing behind slow
    /// general requests on `connection` or behind one another.
    pub spawn_connections: Arc<SpawnConnectionPool>,
    pub remote_connections: Arc<parking_lot::Mutex<HashMap<String, Arc<RemoteSessionSlot>>>>,
    pub local_connections: Arc<parking_lot::Mutex<HashMap<String, Arc<LocalSessionSlot>>>>,
    pub epoch: Arc<parking_lot::RwLock<Option<u64>>>,
    /// The capability set of the daemon epoch this client last handshook with, as
    /// `(epoch, capabilities)`. A capability check answers from it without the shared
    /// `connection` lock, so a paste never queues behind an unrelated in-flight request.
    capability_cache: Arc<parking_lot::RwLock<Option<EpochCapabilities>>>,
    pub upgrade_requested: Arc<AtomicBool>,
    /// Set when an upgrade attempt ended transiently: the latch was released, and no new attempt
    /// is admitted before this instant.
    pub upgrade_retry_after: Arc<parking_lot::Mutex<Option<std::time::Instant>>>,
    /// Sessions classified local, keyed by session id, with the daemon epoch they were classified
    /// under. An entry is valid only while the client still talks to that epoch.
    local_control_verified: Arc<parking_lot::Mutex<HashMap<String, u64>>>,
    pub spawn_lock: Arc<Mutex<()>>,
    /// `Some(wait)`: only talk to a daemon that already owns the endpoint, waiting up to `wait`
    /// for it to publish. Such a client never starts a daemon, never requests an upgrade and
    /// reports a protocol mismatch without acting on it (CLI probes such as `remote status`).
    pub existing_only: Option<Duration>,
    lifecycle: std::marker::PhantomData<fn() -> L>,
}

impl<L: DaemonLifecycle> Default for DaemonClient<L> {
    fn default() -> Self {
        Self::new()
    }
}

/// Budgets independent of the lifecycle.
impl<L> DaemonClient<L> {
    /// Returns a handle sharing all underlying connections/caches with a different lifecycle type.
    pub fn with_lifecycle<M>(&self) -> DaemonClient<M> {
        DaemonClient {
            socket_path: self.socket_path.clone(),
            connection: Arc::clone(&self.connection),
            request_connections: Arc::clone(&self.request_connections),
            interactive_connection: Arc::clone(&self.interactive_connection),
            spawn_connections: Arc::clone(&self.spawn_connections),
            remote_connections: Arc::clone(&self.remote_connections),
            local_connections: Arc::clone(&self.local_connections),
            epoch: Arc::clone(&self.epoch),
            capability_cache: Arc::clone(&self.capability_cache),
            upgrade_requested: Arc::clone(&self.upgrade_requested),
            upgrade_retry_after: Arc::clone(&self.upgrade_retry_after),
            local_control_verified: Arc::clone(&self.local_control_verified),
            spawn_lock: Arc::clone(&self.spawn_lock),
            existing_only: self.existing_only,
            lifecycle: std::marker::PhantomData,
        }
    }
    /// Upper bound on a single JSON-line `DaemonRequest` sent to the local daemon for paired-host
    /// operations. Covers the largest valid paired-host request body (`EXCHANGE_BODY_MAX` = 2 MiB
    /// for `SupervisorPeerMemorySync`, plus `MACHINE_JSON_MAX_BYTES` = 64 KiB for chunked uploads
    /// like `PasteUploadChunk` where 32 KiB raw bytes base64-encode to ~44 KiB) with envelope room.
    pub const PAIRED_HOST_REQUEST_LIMIT: usize =
        ferryx_hub_proto::sync::EXCHANGE_BODY_MAX + 64 * 1024;

    /// Upper bound on a single JSON-line `DaemonResponse` read back from the local daemon for
    /// paired-host operations. Covers both `SUPERVISOR_READ_JSON_MAX_BYTES` and
    /// `EXCHANGE_BODY_MAX` (2 MiB each) with envelope room.
    const PAIRED_HOST_RESPONSE_LIMIT: usize = {
        let max_body = if crate::remote::machine_protocol::SUPERVISOR_READ_JSON_MAX_BYTES
            > ferryx_hub_proto::sync::EXCHANGE_BODY_MAX
        {
            crate::remote::machine_protocol::SUPERVISOR_READ_JSON_MAX_BYTES
        } else {
            ferryx_hub_proto::sync::EXCHANGE_BODY_MAX
        };
        max_body + 64 * 1024
    };

    pub const PAIRED_MUTATION_BUDGET_SECS: u64 = 60;

    pub const PAIRED_CAPABILITIES_BUDGET_SECS: u64 = 45;

    pub const PAIRED_JOURNAL_BUDGET_SECS: u64 = 45;

    pub const PAIRED_QUERY_BUDGET_SECS: u64 = 45;

    pub const PAIRED_TICKET_BUDGET_SECS: u64 = 45;

    pub const PAIRED_HANDSHAKE_MARGIN_SECS: u64 = 30;

    pub const PAIRED_MUTATION_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_JOURNAL_BUDGET_SECS
            + Self::PAIRED_MUTATION_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );

    pub const PAIRED_QUERY_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_JOURNAL_BUDGET_SECS
            + Self::PAIRED_QUERY_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );

    pub const PAIRED_REATTACH_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_QUERY_BUDGET_SECS
            + Self::PAIRED_TICKET_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );

    pub const PAIRED_REVOKE_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );

    pub const PAIRED_DEFAULT_OUTER_TIMEOUT: Duration = Duration::from_secs(45);

    pub const REMOTE_CONTROL_OUTER_TIMEOUT: Duration = Duration::from_secs(
        crate::ssh::bridge::DEFAULT_RPC_TIMEOUT.as_secs() * 2
            + crate::terminal::remote::INPUT_QUEUE_TIMEOUT.as_secs()
            + 5,
    );

    pub fn outer_deadline_for_request(request: &DaemonRequest) -> Duration {
        match request {
            DaemonRequest::PairedHostOperation { request: op } => {
                if let crate::paired_host::client::Operation::AgentControl {
                    op:
                        ferryx_agent_control_proto::AgentControlOp::Wait { timeout_ms, .. }
                        | ferryx_agent_control_proto::AgentControlOp::WaitMulti { timeout_ms, .. },
                    ..
                } = &op.operation
                {
                    std::time::Duration::from_millis(
                        (*timeout_ms)
                            .min(ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                            .saturating_add(15_000),
                    )
                } else if op.operation.is_mutation() {
                    Self::PAIRED_MUTATION_OUTER_TIMEOUT
                } else {
                    Self::PAIRED_QUERY_OUTER_TIMEOUT
                }
            }
            DaemonRequest::AgentControl {
                request:
                    ferryx_agent_control_proto::AgentControlOp::Wait { timeout_ms, .. }
                    | ferryx_agent_control_proto::AgentControlOp::WaitMulti { timeout_ms, .. },
                ..
            } => std::time::Duration::from_millis(
                (*timeout_ms)
                    .min(ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                    .saturating_add(15_000),
            ),
            // A blocking ask holds the connection until the user answers or `expires_at_ms`
            // elapses (plus a short grace window so the daemon returns its structured expiry).
            DaemonRequest::AgentControl {
                request: ferryx_agent_control_proto::AgentControlOp::Ask(payload),
                ..
            } if payload.hold.blocking => {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as u64);
                let wait_ms = payload
                    .expires_at_ms
                    .map(|deadline| deadline.saturating_sub(now_ms))
                    .unwrap_or(600_000)
                    .min(86_400_000);
                std::time::Duration::from_millis(wait_ms.saturating_add(15_000))
            }
            // A delivery waits for the pane to be ready, the target's submit, then its turn
            // start, on top of the paired host's own budget for all three.
            DaemonRequest::AgentControl {
                request: ferryx_agent_control_proto::AgentControlOp::Deliver { observe_ms, .. },
                ..
            } => {
                ferryx_agent_control_proto::delivery::PANE_READY_WAIT
                    + ferryx_agent_control_proto::delivery::observe_deadline(*observe_ms)
                    + std::time::Duration::from_millis(
                        crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS,
                    )
                    + std::time::Duration::from_secs(25)
            }
            DaemonRequest::PairedTerminalReattach { .. }
            | DaemonRequest::PairedTerminalAttachFresh { .. } => {
                Self::PAIRED_REATTACH_OUTER_TIMEOUT
            }
            // The daemon re-checks Capabilities before it revokes.
            DaemonRequest::PairedHostRevoke { .. } => Self::PAIRED_REVOKE_OUTER_TIMEOUT,
            DaemonRequest::RemoteWrite { .. } | DaemonRequest::RemoteResize { .. } => {
                Self::REMOTE_CONTROL_OUTER_TIMEOUT
            }
            _ => Self::PAIRED_DEFAULT_OUTER_TIMEOUT,
        }
    }
}

impl<L: DaemonLifecycle> DaemonClient<L> {
    pub fn new() -> Self {
        Self {
            socket_path: Self::resolve_default_socket_path(),
            connection: Arc::new(Mutex::new(None)),
            request_connections: Arc::new(ConnectionPool::new(REQUEST_CONNECTION_POOL_SIZE)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(ConnectionPool::new(SPAWN_CONNECTION_POOL_SIZE)),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::new(AtomicBool::new(false)),
            upgrade_retry_after: Arc::new(parking_lot::Mutex::new(None)),
            local_control_verified: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: None,
            lifecycle: std::marker::PhantomData,
        }
    }

    pub fn new_with_socket(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            connection: Arc::new(Mutex::new(None)),
            request_connections: Arc::new(ConnectionPool::new(REQUEST_CONNECTION_POOL_SIZE)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(ConnectionPool::new(SPAWN_CONNECTION_POOL_SIZE)),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::new(AtomicBool::new(false)),
            upgrade_retry_after: Arc::new(parking_lot::Mutex::new(None)),
            local_control_verified: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: None,
            lifecycle: std::marker::PhantomData,
        }
    }

    /// A client of the daemon that already owns this machine's endpoint; see `existing_only`.
    pub fn existing_only(wait: Duration) -> Self {
        Self::existing_only_at(Self::resolve_default_socket_path(), wait)
    }

    /// [`Self::existing_only`] against an explicit endpoint.
    pub fn existing_only_at(socket_path: PathBuf, wait: Duration) -> Self {
        Self {
            existing_only: Some(wait),
            lifecycle: std::marker::PhantomData,
            ..Self::new_with_socket(socket_path)
        }
    }

    /// A paste owns its connection slots until its final chunk completes. Key input
    /// must not wait for that chunk's reply on the ordinary per-session socket.
    pub fn paste_client(&self) -> Self {
        Self {
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            ..self.clone()
        }
    }

    pub async fn invalidate_cached_connections(&self) {
        self.request_connections.clear();
        *self.connection.lock().await = None;
        *self.interactive_connection.lock().await = None;
        *self.capability_cache.write() = None;
        self.spawn_connections.clear();
        self.local_connections.lock().clear();
        self.remote_connections.lock().clear();
        self.local_control_verified.lock().clear();
    }

    async fn split_connect_until(
        &self,
        identity: Option<&SplitIdentity>,
        deadline: tokio::time::Instant,
        require_capability: bool,
    ) -> Result<(ActiveConnection, u64, Option<u64>), IpcError> {
        let path = self.socket_path.clone();
        let (credential, endpoint) = split_until(
            deadline,
            identity,
            "connect",
            SplitDelivery::NotSent,
            async {
                ferryx_foundation::blocking::run_blocking(move || {
                    Self::validate_existing_socket_path(&path)?;
                    let credential = read_transport_token_for(&path);
                    #[cfg(unix)]
                    let endpoint = path;
                    #[cfg(not(unix))]
                    let endpoint = {
                        let port = fs::read_to_string(&path).map_err(|error| {
                            IpcError::new(IpcErrorCode::IoError, error.to_string())
                        })?;
                        let port: u16 =
                            port.trim()
                                .parse()
                                .map_err(|error: std::num::ParseIntError| {
                                    IpcError::new(IpcErrorCode::ParseError, error.to_string())
                                })?;
                        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port)
                    };
                    Ok((credential, endpoint))
                })
                .await
            },
        )
        .await?;
        let stream = split_until(
            deadline,
            identity,
            "connect",
            SplitDelivery::NotSent,
            async {
                DaemonStream::connect(endpoint)
                    .await
                    .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
            },
        )
        .await?;
        let (reader, writer) = stream.into_split();
        let mut connection = ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        };
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: credential,
            },
            identity,
            deadline,
            true,
        )
        .await?;
        match response {
            DaemonResponse::HandshakeOk {
                version,
                epoch,
                capabilities,
                admission_time_unix_ms,
                ..
            } if version == DAEMON_PROTOCOL_VERSION => {
                if require_capability
                    && (!capabilities
                        .iter()
                        .any(|value| value == LOCAL_SPLIT_LIFECYCLE_CAPABILITY)
                        || admission_time_unix_ms.is_none())
                {
                    return Err(split_transport_error(
                        IpcError::new(
                            IpcErrorCode::UnsupportedCapability,
                            "Daemon does not support local split lifecycle",
                        ),
                        identity,
                        "handshake",
                        SplitDelivery::NotSent,
                    ));
                }
                connection.capabilities = capabilities;
                Ok((connection, epoch, admission_time_unix_ms))
            }
            DaemonResponse::HandshakeOk { version, .. } => Err(split_transport_error(
                daemon_protocol_mismatch_error(DAEMON_PROTOCOL_VERSION, version),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
            DaemonResponse::ProtocolMismatch {
                expected_version,
                received_version,
            } => Err(split_transport_error(
                daemon_protocol_mismatch_error(expected_version, received_version),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(split_transport_error(
                    error,
                    identity,
                    "handshake",
                    SplitDelivery::NotSent,
                ))
            }
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected handshake response"),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
        }
    }

    pub async fn prepare_local_split_until(
        &self,
        request_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<SplitIdentity, IpcError> {
        let (_connection, epoch, admission_time) =
            self.split_connect_until(None, deadline, true).await?;
        let expires_at_unix_ms = admission_time
            .and_then(|time| time.checked_add(LOCAL_SPLIT_VALIDITY_MS))
            .ok_or_else(|| IpcError::internal("Invalid daemon admission clock"))?;
        Ok(SplitIdentity {
            request_id: request_id.into(),
            origin_epoch: epoch.to_string(),
            expires_at_unix_ms,
        })
    }

    async fn split_request_until(
        &self,
        mut request: DaemonRequest,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonResponse, IpcError> {
        let (mut connection, epoch, _) = self
            .split_connect_until(Some(identity), deadline, true)
            .await?;
        if let DaemonRequest::Spawn {
            local_split: Some(envelope),
            ..
        } = &mut request
        {
            if envelope.origin_epoch != epoch {
                return Err(split_transport_error(
                    IpcError::new(
                        IpcErrorCode::SpawnEpochChanged,
                        "Daemon epoch changed before Create",
                    ),
                    Some(identity),
                    "beforeWrite",
                    SplitDelivery::NotSent,
                ));
            }
            envelope.remaining_ms = u64::try_from(
                deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
        }
        // Every daemon new enough to know a launch profile lists all capabilities in its
        // handshake.
        if carries_launch_profile(&request)
            && !connection.has_capability(crate::daemon::protocol::AGENT_LAUNCH_PROFILE_CAPABILITY)
        {
            return Err(split_transport_error(
                IpcError::new(
                    IpcErrorCode::Unsupported,
                    "The running Ferryx daemon does not support agent launch profiles",
                ),
                Some(identity),
                "handshake",
                SplitDelivery::NotSent,
            ));
        }
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &request,
            Some(identity),
            deadline,
            false,
        )
        .await?;
        match response {
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(split_transport_error(
                    error,
                    Some(identity),
                    "response",
                    SplitDelivery::Confirmed,
                ))
            }
            response => Ok(response),
        }
    }

    pub async fn describe_session_until(
        &self,
        session_id: &str,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSessionDetails, IpcError> {
        match self
            .split_request_until(
                DaemonRequest::DescribeSession {
                    session_id: session_id.into(),
                },
                identity,
                deadline,
            )
            .await?
        {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected describe response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    /// Split preparation registers its workspace over a dedicated connection, so an unrelated
    /// request queued on the shared general connection cannot consume the split's stage budget.
    pub async fn register_workspace_until(
        &self,
        workspace_id: &str,
        repo_root: &str,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<(), IpcError> {
        match self
            .split_request_until(
                DaemonRequest::RegisterWorkspace {
                    workspace_id: workspace_id.into(),
                    repo_root: repo_root.into(),
                },
                identity,
                deadline,
            )
            .await?
        {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected register workspace response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn describe_session_bounded_until(
        &self,
        session_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSessionDetails, IpcError> {
        let (mut connection, _, _) = self.split_connect_until(None, deadline, false).await?;
        match split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::DescribeSession {
                session_id: session_id.into(),
            },
            None,
            deadline,
            false,
        )
        .await?
        {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal("Unexpected bounded describe response")),
        }
    }

    pub async fn create_local_split_until(
        &self,
        prepared: &PreparedLocalSplit,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSpawnResult, IpcError> {
        self.create_local_split_with_startup_until(prepared, None, deadline)
            .await
    }

    /// [`Self::create_local_split_until`] with the split shell's startup. The daemon accepts only
    /// `TerminalStartup::Shell` here, and only when it advertises `SHELL_ENV_CAPABILITY`.
    pub async fn create_local_split_with_startup_until(
        &self,
        prepared: &PreparedLocalSplit,
        startup: Option<TerminalStartup>,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSpawnResult, IpcError> {
        let identity = &prepared.identity;
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        match self.local_split_status_until(identity, deadline).await? {
            SplitOperationResult::Created {
                session_id,
                daemon_epoch,
                session,
                ..
            } => {
                // A recorded creation answers this request only when it was created from the SAME
                // parameters. Returning it unconditionally made the journal's fingerprint check
                // unreachable for a reused identity: this path short-circuits before the daemon
                // ever compares fingerprints, so a conflicting-fingerprint request was answered
                // with the other request's session instead of being rejected. Measured:
                // `conflictRejected=0` with all eight conflicting requests settling onto one
                // session. A true duplicate still matches every field and keeps its idempotent
                // answer; only a genuine mismatch is a conflict.
                //
                // `cwd` is deliberately not compared: the daemon records the canonicalized path
                // while `prepared.cwd` is the pre-canonicalization string, so a textual compare
                // would reject honest duplicates on Windows (`\\?\` prefixes).
                let geometry_differs =
                    session.cols != prepared.cols || session.rows != prepared.rows;
                let workspace_differs = session
                    .workspace_id
                    .as_deref()
                    .is_some_and(|recorded| recorded != prepared.workspace_id);
                let worktree_differs = session.worktree != prepared.worktree;
                if geometry_differs || workspace_differs || worktree_differs {
                    return Err(IpcError::spawn_request_conflict(
                        "Split request identity was reused with different parameters",
                    ));
                }
                return Ok(DaemonSpawnResult {
                    session_id,
                    epoch: daemon_epoch,
                    session: *session,
                });
            }
            SplitOperationResult::Absent { can_create: true } => {}
            operation => {
                let error = match operation {
                    SplitOperationResult::Cancelled => IpcError::spawn_cancelled("Split request was cancelled"),
                    SplitOperationResult::Absent { can_create: false } => IpcError::spawn_request_expired("Split identity expired; prepare a new request"),
                    SplitOperationResult::Failed { error, .. } => error,
                    _ => IpcError::new(IpcErrorCode::OperationOutcomeUnknown, "Split publication requires status reconciliation; do not create another request"),
                };
                return Err(error);
            }
        }
        let request = DaemonRequest::Spawn {
            client_request_id: identity.request_id.clone(),
            workspace_id: prepared.workspace_id.clone(),
            worktree: prepared.worktree.clone(),
            cwd: Some(prepared.cwd.clone()),
            cols: prepared.cols,
            rows: prepared.rows,
            shell: prepared.shell.clone(),
            startup,
            session_id: None,
            local_split: Some(LocalSplitEnvelope {
                origin_epoch,
                expires_at_unix_ms: identity.expires_at_unix_ms,
                remaining_ms: 0,
            }),
        };
        match self
            .split_request_until(request, identity, deadline)
            .await?
        {
            DaemonResponse::SpawnOk {
                session_id,
                epoch,
                session,
            } => Ok(DaemonSpawnResult {
                session_id,
                epoch,
                session,
            }),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected Create response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn local_split_status_until(
        &self,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        let request = DaemonRequest::SpawnOperationStatus {
            client_request_id: identity.request_id.clone(),
            origin_epoch,
            expires_at_unix_ms: identity.expires_at_unix_ms,
        };
        self.local_split_operation_until(request, identity, deadline)
            .await
    }

    pub async fn cancel_local_split_until(
        &self,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        let request = DaemonRequest::CancelSpawnOperation {
            client_request_id: identity.request_id.clone(),
            origin_epoch,
            expires_at_unix_ms: identity.expires_at_unix_ms,
        };
        self.local_split_operation_until(request, identity, deadline)
            .await
    }

    async fn local_split_operation_until(
        &self,
        request: DaemonRequest,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        match self
            .split_request_until(request, identity, deadline)
            .await?
        {
            DaemonResponse::SpawnOperationOk { operation } => Ok(operation),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected operation response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn attach_until(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        deadline: tokio::time::Instant,
        control_only: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        let (mut connection, _, _) = self.split_connect_until(None, deadline, false).await?;
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::Attach {
                session_id: session_id.into(),
                after_sequence,
                control_only,
                binary_output: true,
                handles_vt_queries: false,
                history_as_segments: true,
            },
            None,
            deadline,
            false,
        )
        .await?;
        split_until(
            deadline,
            None,
            "attachInstall",
            SplitDelivery::Confirmed,
            async { Ok(()) },
        )
        .await?;
        Self::attachment_from_response(session_id, response, connection.reader, connection.writer)
    }

    fn attachment_from_response(
        session_id: &str,
        attach_resp: DaemonResponse,
        reader: BufReader<OwnedReadHalf>,
        write_half: OwnedWriteHalf,
    ) -> Result<DaemonAttachment, IpcError> {
        match attach_resp {
            DaemonResponse::AttachOk {
                epoch,
                session_id: resp_session_id,
                start_sequence,
                end_sequence,
                gap,
                mut history,
                pty_cols,
                pty_rows,
                mut history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                restore_segmented_history(&mut history, &mut history_segments);
                if resp_session_id != session_id {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "Attach response session mismatch",
                    ));
                }
                let segments = history_segments
                    .into_iter()
                    .map(|wire| crate::terminal::output_hub::HistorySegment {
                        cols: wire.cols,
                        rows: wire.rows,
                        bytes: wire.bytes.to_vec(),
                    })
                    .collect();

                let (rx, task) = spawn_attach_stream_reader(
                    reader,
                    write_half,
                    resp_session_id.clone(),
                    binary_output,
                );

                Ok(DaemonAttachment {
                    session_id: resp_session_id,
                    epoch,
                    start_sequence,
                    end_sequence,
                    gap,
                    history,
                    history_segments: segments,
                    pty_cols,
                    pty_rows,
                    remote_generation,
                    vt_query_ownership,
                    messages: rx,
                    stream_task: task,
                })
            }
            DaemonResponse::Error {
                message,
                code,
                details,
            } => Err(parse_attach_error_response(
                message, code, details, session_id,
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response for attach",
            )),
        }
    }

    async fn paired_host_exchange(
        connection: &mut ActiveConnection,
        request: &DaemonRequest,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        use crate::paired_host::service::ServiceError;
        use tokio::io::AsyncReadExt;
        let mut bytes = serde_json::to_vec(request).map_err(|_| ServiceError::unavailable())?;
        if bytes.len() > Self::PAIRED_HOST_REQUEST_LIMIT {
            return Err(ServiceError::new(
                "PAYLOAD_TOO_LARGE",
                format!(
                    "paired host request ({} bytes) exceeds local daemon frame limit ({} bytes)",
                    bytes.len(),
                    Self::PAIRED_HOST_REQUEST_LIMIT
                ),
            ));
        }
        bytes.push(b'\n');
        connection
            .writer
            .write_all(&bytes)
            .await
            .map_err(|_| ServiceError::unavailable())?;
        connection
            .writer
            .flush()
            .await
            .map_err(|_| ServiceError::unavailable())?;
        let mut response = Vec::new();
        const LIMIT: usize = DaemonClient::<()>::PAIRED_HOST_RESPONSE_LIMIT;
        (&mut connection.reader)
            .take((LIMIT + 1) as u64)
            .read_until(b'\n', &mut response)
            .await
            .map_err(|_| ServiceError::unavailable())?;
        if response.len() > LIMIT || response.last() != Some(&b'\n') {
            return Err(ServiceError::unavailable());
        }
        serde_json::from_slice(&response).map_err(|_| ServiceError::unavailable())
    }

    /// Connect only: capability absence never triggers spawn, upgrade, or retry.
    async fn paired_host_request(
        &self,
        request: DaemonRequest,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        let timeout = Self::outer_deadline_for_request(&request);
        self.paired_host_request_with_timeout(request, timeout)
            .await
    }

    async fn paired_host_request_with_timeout(
        &self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        use crate::paired_host::service::ServiceError;
        tokio::time::timeout(timeout, async {
            let mut connection = self.paired_host_connection().await?;
            match Self::paired_host_exchange(&mut connection, &request).await? {
                DaemonResponse::PairedHostError { error } => Err(error),
                response => Ok(response),
            }
        })
        .await
        .map_err(|_| ServiceError::new("TIMEOUT", "operation timed out"))?
    }

    /// Converts an [`Self::existing_only_absence`] error into a paired-host [`ServiceError`]
    /// using structured [`IpcErrorCode`] matching first (preferring typed codes over raw message
    /// strings).
    fn paired_host_error_from_absence(
        absence: IpcError,
    ) -> crate::paired_host::service::ServiceError {
        use crate::paired_host::service::ServiceError;
        match absence.code {
            IpcErrorCode::DaemonAccessDenied => {
                ServiceError::new(DAEMON_ACCESS_DENIED, absence.message)
            }
            IpcErrorCode::HostUnavailable if absence.message == EXISTING_ONLY_NO_DAEMON_MESSAGE => {
                ServiceError::new(DAEMON_NOT_RUNNING, absence.message).with_retryable(true)
            }
            _ => ServiceError::unavailable(),
        }
    }

    /// Why a paired-host request reached no daemon. An existing-only client (`remote ssh-grant`)
    /// answers [`DAEMON_NOT_RUNNING`] when no daemon owns the endpoint, so `ssh-grant` can exit
    /// with the code the SSH router starts the target's daemon on; an access-denied endpoint
    /// answers [`DAEMON_ACCESS_DENIED`] without claiming the daemon is stopped; every other
    /// failure keeps `PAIRED_HOST_UNAVAILABLE`.
    async fn paired_host_unreachable(&self) -> crate::paired_host::service::ServiceError {
        use crate::paired_host::service::ServiceError;
        if self.existing_only.is_none() {
            return ServiceError::unavailable();
        }
        Self::paired_host_error_from_absence(self.existing_only_absence().await)
    }

    async fn paired_host_connection(
        &self,
    ) -> crate::paired_host::service::Result<ActiveConnection> {
        use crate::paired_host::service::ServiceError;
        let stream = if let Some(wait) = self.existing_only {
            self.wait_for_existing_daemon(wait)
                .await
                .map_err(Self::paired_host_error_from_absence)?
        } else {
            let socket_path = self.socket_path.clone();
            let reachable = ferryx_foundation::blocking::run_blocking(move || {
                Self::validate_existing_socket_path(&socket_path)
            })
            .await
            .is_ok();
            let stream = if reachable {
                Self::connect_socket(&self.socket_path).await.ok()
            } else {
                None
            };
            let Some(stream) = stream else {
                return Err(self.paired_host_unreachable().await);
            };
            stream
        };
        let credential = read_transport_token_for(&self.socket_path);
        let (reader, writer) = stream.into_split();
        let mut connection = ActiveConnection {
            reader: BufReader::new(reader),
            writer,
            capabilities: Vec::new(),
        };
        connection.capabilities = match Self::paired_host_exchange(
            &mut connection,
            &DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: credential,
            },
        )
        .await?
        {
            DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                capabilities,
                ..
            } => capabilities,
            _ => return Err(ServiceError::unavailable()),
        };
        if connection.needs_capability_fallback("pairedHostInventoryV1") {
            let capabilities =
                match Self::paired_host_exchange(&mut connection, &DaemonRequest::GetCapabilities)
                    .await?
                {
                    DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                    _ => return Err(ServiceError::unavailable()),
                };
            connection.merge_capabilities(capabilities);
        }
        if !connection.has_capability("pairedHostInventoryV1") {
            return Err(ServiceError::unavailable());
        }
        Ok(connection)
    }

    async fn paired_host_optional_request(
        &self,
        required_capability: &str,
        request: DaemonRequest,
    ) -> crate::paired_host::service::Result<Option<DaemonResponse>> {
        use crate::paired_host::service::ServiceError;
        tokio::time::timeout(Self::outer_deadline_for_request(&request), async {
            let mut connection = self.paired_host_connection().await?;
            if connection.needs_capability_fallback(required_capability) {
                let capabilities = match Self::paired_host_exchange(
                    &mut connection,
                    &DaemonRequest::GetCapabilities,
                )
                .await?
                {
                    DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                    _ => return Err(ServiceError::unavailable()),
                };
                connection.merge_capabilities(capabilities);
            }
            if !connection.has_capability(required_capability) {
                return Ok(None);
            }
            match Self::paired_host_exchange(&mut connection, &request).await? {
                DaemonResponse::PairedHostError { error } => Err(error),
                response => Ok(Some(response)),
            }
        })
        .await
        .map_err(|_| ServiceError::new("TIMEOUT", "operation timed out"))?
    }
    pub async fn paired_terminal_reattach(
        &self,
        descriptor: crate::terminal::paired_daemon::Descriptor,
    ) -> Result<(String, crate::scoped_contracts::Epoch), crate::paired_host::client::ClientError>
    {
        self.paired_terminal_reattach_in(descriptor, None).await
    }

    /// [`Self::paired_terminal_reattach`], recording the pane for the `ssh:` project it is shown in.
    pub async fn paired_terminal_reattach_in(
        &self,
        descriptor: crate::terminal::paired_daemon::Descriptor,
        workspace_id: Option<String>,
    ) -> Result<(String, crate::scoped_contracts::Epoch), crate::paired_host::client::ClientError>
    {
        use crate::paired_host::client::ClientError;
        match self
            .paired_host_request(DaemonRequest::PairedTerminalReattach {
                descriptor,
                workspace_id,
            })
            .await
            .map_err(|e| ClientError::local(&e.code))?
        {
            DaemonResponse::PairedTerminalReattachOk {
                session_id,
                generation,
            } => Ok((session_id, generation)),
            DaemonResponse::PairedHostOperationError { error } => Err(error),
            _ => Err(ClientError::local("PAIRED_PROXY_UNAVAILABLE")),
        }
    }

    /// Installs a paired terminal proxy for a freshly created session, skipping the pre-WebSocket
    /// `GET /api/v1/sessions/{id}` round trip on its first attach. Falls back transparently to
    /// [`Self::paired_terminal_reattach`] when talking to an older daemon.
    pub async fn paired_terminal_attach_fresh(
        &self,
        descriptor: crate::terminal::paired_daemon::Descriptor,
    ) -> Result<(String, crate::scoped_contracts::Epoch), crate::paired_host::client::ClientError>
    {
        use crate::paired_host::client::ClientError;
        match self
            .paired_host_request(DaemonRequest::PairedTerminalAttachFresh {
                descriptor: descriptor.clone(),
            })
            .await
        {
            Ok(DaemonResponse::PairedTerminalReattachOk {
                session_id,
                generation,
            }) => Ok((session_id, generation)),
            Ok(DaemonResponse::PairedHostOperationError { error }) => Err(error),
            Ok(DaemonResponse::Error { .. }) | Err(_) => {
                self.paired_terminal_reattach(descriptor).await
            }
            Ok(_) => Err(ClientError::local("PAIRED_PROXY_UNAVAILABLE")),
        }
    }

    pub async fn retry_paired_session(
        &self,
        backend_session_id: String,
        daemon_epoch: String,
        incarnation: String,
        takeover: bool,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::RetryPairedSession {
            backend_session_id,
            daemon_epoch,
            incarnation,
            takeover,
        })
        .await
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_load_history(
        &self,
        backend_session_id: String,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::PairedLoadHistory { backend_session_id })
            .await
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_recovery_outcome(
        &self,
        backend_session_id: String,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::PairedRecoveryOutcome { backend_session_id })
            .await
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_terminal_detach(
        &self,
        session_id: String,
    ) -> crate::paired_host::service::Result<()> {
        match self
            .paired_host_request(DaemonRequest::PairedTerminalDetach { session_id })
            .await?
        {
            DaemonResponse::CloseOk => Ok(()),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_terminal_descriptor(
        &self,
        session_id: String,
    ) -> Result<
        Option<crate::terminal::paired_daemon::Descriptor>,
        crate::paired_host::client::ClientError,
    > {
        match self
            .paired_host_request(DaemonRequest::PairedTerminalDescriptor {
                session_id: session_id.clone(),
            })
            .await
            .map_err(|e| crate::paired_host::client::ClientError::local(&e.code))?
        {
            DaemonResponse::PairedTerminalDescriptorOk { descriptor } => Ok(descriptor),
            // P12 (round 2 & 3): daemon errors and unexpected response variants
            // are NOT "no descriptor" — propagate them so close_terminal cannot
            // silently skip the remote close on a lookup failure.
            DaemonResponse::Error {
                message: _, code, ..
            } => Err(crate::paired_host::client::ClientError {
                code: code.unwrap_or_else(|| "DESCRIPTOR_LOOKUP_FAILED".into()),
                machine_error: None,
                ambiguous: false,
                request_id: Some(session_id),
            }),
            _ => Err(crate::paired_host::client::ClientError {
                code: "UNEXPECTED_DAEMON_RESPONSE".into(),
                machine_error: None,
                ambiguous: false,
                request_id: Some(session_id),
            }),
        }
    }
    pub async fn remote_allocate_attach_session(
        &self,
    ) -> crate::paired_host::service::Result<crate::remote::attach_client::AttachSession> {
        match self
            .paired_host_request(DaemonRequest::RemoteAllocateAttachSession)
            .await?
        {
            DaemonResponse::RemoteAttachSessionOk {
                session_id,
                machine_id,
                machine_attach_public_key,
                enrollment_epoch,
                relay_origin,
            } => Ok(crate::remote::attach_client::AttachSession {
                session_id,
                machine_id,
                machine_attach_public_key,
                enrollment_epoch,
                relay_origin,
            }),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    pub async fn paired_host_list(
        &self,
    ) -> crate::paired_host::service::Result<Vec<crate::paired_host::inventory::HostView>> {
        match self
            .paired_host_request(DaemonRequest::PairedHostList)
            .await?
        {
            DaemonResponse::PairedHostListOk { hosts } => Ok(hosts),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// `Ok(None)` when the running daemon predates `pairedHostReachabilityV1`: the request
    /// is then never sent, so an old daemon never sees an unknown request type.
    pub async fn paired_host_reachability_list(
        &self,
    ) -> crate::paired_host::service::Result<
        Option<Vec<crate::paired_host::reachability::HostReachability>>,
    > {
        match self
            .paired_host_optional_request(
                crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY,
                DaemonRequest::PairedHostReachabilityList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostReachabilityListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// Never sends the new request to a daemon that predates this capability.
    pub async fn paired_host_platform_list(
        &self,
    ) -> crate::paired_host::service::Result<
        Option<Vec<crate::paired_host::platform_view::HostPlatformView>>,
    > {
        match self
            .paired_host_optional_request(
                crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY,
                DaemonRequest::PairedHostPlatformList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostPlatformListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    /// `Ok(None)` when the running daemon predates `pairedHostRouteV1`: the request is then
    /// never sent, so an old daemon never sees an unknown request type.
    pub async fn paired_host_route_list(
        &self,
    ) -> crate::paired_host::service::Result<Option<Vec<crate::paired_host::route_view::HostRoute>>>
    {
        match self
            .paired_host_optional_request(
                crate::paired_host::route_view::PAIRED_HOST_ROUTE_CAPABILITY,
                DaemonRequest::PairedHostRouteList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostRouteListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_operation(
        &self,
        request: crate::paired_host::client::OperationRequest,
    ) -> Result<
        crate::paired_host::client::OperationResponse,
        crate::paired_host::client::ClientError,
    > {
        use crate::paired_host::client::{ClientError, Operation};
        let request_id = match &request.operation {
            Operation::RegisterProject { request } => Some(request.request_id.clone()),
            Operation::UnregisterProject { request, .. } => Some(request.request_id.clone()),
            Operation::CreateWorktree { request } => Some(request.request_id.clone()),
            Operation::DeleteWorktree { request } => Some(request.request_id.clone()),
            Operation::CreateSession { request } => Some(request.request_id.clone()),
            Operation::CloseSession { request, .. } => Some(request.request_id.clone()),
            Operation::PasteUploadChunk { request } => Some(request.request_id.clone()),
            Operation::Capabilities
            | Operation::AgentAccounts
            | Operation::Directories { .. }
            | Operation::DiscoverRepos { .. }
            | Operation::Projects
            | Operation::Worktrees { .. }
            | Operation::WorktreeStatus { .. }
            | Operation::Sessions { .. }
            | Operation::Session { .. }
            | Operation::DagStream { .. }
            | Operation::SocketForward
            | Operation::Exec
            | Operation::ExecJobStart { .. }
            | Operation::ExecJobStatus { .. }
            | Operation::ExecJobOutput { .. }
            | Operation::ExecJobSignal { .. }
            | Operation::ExecJobDelete { .. }
            | Operation::TcpForward
            | Operation::Ssh
            | Operation::FileRead { .. }
            | Operation::FileWrite { .. }
            | Operation::FileList { .. }
            | Operation::FileMkdir { .. }
            | Operation::LayoutGet { .. }
            // A layout write carries no journal id: its base revision makes a replay a no-op.
            | Operation::LayoutPut { .. }
            | Operation::ViewGet { .. }
            // Also a base-revision compare-and-set.
            | Operation::ViewPut { .. }
            | Operation::Resources
            | Operation::ResourceProcesses { .. }
            | Operation::KillProcess { .. }
            | Operation::RestorePane { .. }
            | Operation::Operation { .. } => None,
            // A browser command carries no journal id: the host's driver lease, not a replay
            // token, is what keeps a repeated command from applying twice.
            Operation::Browser { .. }
            | Operation::BrowserSessions
            | Operation::BrowserOpen { .. }
            | Operation::BrowserClose { .. }
            | Operation::BrowserEngineStatus
            | Operation::BrowserEngineInstall
            | Operation::BrowserAgent => None,
            // Idempotent: a holder's fence push raises a maximum and never types anything.
            Operation::SupervisorFence { .. } => None,
            Operation::AgentControl { op, .. } => op.mutation_request_id(),
            Operation::SupervisorRequest { envelope } => envelope
                .get("requestId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            // A converse names its own request id; a lost answer may have stored the message.
            Operation::SupervisorConverse { input, .. } => input
                .get("requestId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            // A chat send names its request id; the holder runs one id at most once.
            Operation::SupervisorPeerChat { op, .. } => op
                .get("input")
                .and_then(|input| input.get("requestId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            Operation::SupervisorObserve { .. }
            | Operation::LaneLifecycle { .. }
            | Operation::SupervisorRead { .. }
            | Operation::SupervisorControl { .. }
            // An exchange round is idempotent: a merged row is skipped the second time.
            | Operation::SupervisorPeerMemorySync { .. } => None,
        };
        let transport_error = |error: crate::paired_host::service::ServiceError| ClientError {
            // A local payload-size rejection happens before writing to the daemon socket, so the
            // remote mutation definitively did not run and must not be marked ambiguous/retryable.
            ambiguous: request_id.is_some() && error.code != "PAYLOAD_TOO_LARGE",
            code: error.code,
            machine_error: None,
            request_id: request_id.clone(),
        };
        // IPC cannot establish whether the remote mutation committed. In particular,
        // its retained 35s deadline can expire during the inner 40s HTTP attempt.
        // Preserve reconciliation identity without retrying or changing daemon errors.
        let host_id = request.host_id.clone();
        let generation = request.generation;
        let result = match self
            .paired_host_request(DaemonRequest::PairedHostOperation { request })
            .await
            .map_err(transport_error)?
        {
            DaemonResponse::PairedHostOperationOk { response } => Ok(response),
            DaemonResponse::PairedHostOperationError { error } => Err(error),
            _ => Err(transport_error(
                crate::paired_host::service::ServiceError::unavailable(),
            )),
        };
        match result {
            Ok(response) => Ok(response),
            Err(error) => {
                // R5-N4: a definitive UNAUTHORIZED must fence the native inventory
                // to a revoked state; otherwise a later same-generation cached
                // event or list resurrects paired UI state without reauthentication.
                // The daemon revokes only when its own Capabilities re-check confirms
                // the rejection (`MachineClient::confirm_and_revoke`). An expired token is the
                // same auth failure: the probe loop already revokes on it.
                if error.code == "UNAUTHORIZED" || error.code == "TOKEN_EXPIRED" {
                    let _ = self
                        .paired_host_request(DaemonRequest::PairedHostRevoke {
                            host_id,
                            generation,
                        })
                        .await;
                }
                Err(error)
            }
        }
    }
    pub async fn paired_host_capabilities(
        &self,
    ) -> crate::paired_host::service::Result<serde_json::Value> {
        // The connect-only path checks inventory support before forwarding this query.
        match self
            .paired_host_request(DaemonRequest::GetCapabilities)
            .await?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => Ok(serde_json::json!({
                "pairedHostInventoryV1": true,
                "pairedDaemonProxyV1": true,
                "pairedHostE2EV1": capabilities.iter().any(|c| c == "pairedHostE2EV1"),
            })),
            _ => Ok(serde_json::json!({
                "pairedHostInventoryV1": true,
                "pairedDaemonProxyV1": true,
                "pairedHostE2EV1": false,
            })),
        }
    }
    /// The local daemon's advertised capability list, over the connect-only paired path.
    pub async fn paired_daemon_capabilities(
        &self,
    ) -> crate::paired_host::service::Result<Vec<String>> {
        match self
            .paired_host_request(DaemonRequest::GetCapabilities)
            .await?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => Ok(capabilities),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_read(
        &self,
        request: crate::paired_host::inventory::MigrationReceipt,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        match self
            .paired_host_request(DaemonRequest::PairedHostRead { request })
            .await?
        {
            DaemonResponse::PairedHostReadOk { host } => Ok(host),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// The paired row for the Ferryx daemon an SSH host runs, pairing it over SSH when needed.
    pub async fn paired_host_ssh_route(
        &self,
        host: crate::ssh::SshHost,
    ) -> Result<crate::paired_host::inventory::HostView, IpcError> {
        match self
            .send_request(DaemonRequest::PairedHostSshRoute { host })
            .await?
        {
            DaemonResponse::PairedHostReadOk { host } => Ok(host),
            DaemonResponse::WorktreeError { error } => Err(error),
            _ => Err(IpcError::internal(
                "Daemon does not support SSH daemon routing",
            )),
        }
    }
    /// The phase of a Ferryx install the daemon is running on SSH host `host_id`, if any.
    pub async fn ssh_install_progress(&self, host_id: String) -> Result<Option<String>, IpcError> {
        match self
            .send_request(DaemonRequest::SshInstallProgress { host_id })
            .await?
        {
            DaemonResponse::SshInstallProgressOk { phase } => Ok(phase),
            DaemonResponse::WorktreeError { error } => Err(error),
            _ => Err(IpcError::internal(
                "Daemon does not report SSH install progress",
            )),
        }
    }
    pub async fn paired_host_migrate_legacy(
        &self,
        request: crate::paired_host::service::MigrationRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::MigrationReceipt> {
        match self
            .paired_host_request(DaemonRequest::PairedHostMigrateLegacy { request })
            .await?
        {
            DaemonResponse::PairedHostMigrateLegacyOk { receipt } => Ok(receipt),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_forget(
        &self,
        host_id: String,
        expected_generation: crate::scoped_contracts::Epoch,
    ) -> crate::paired_host::service::Result<()> {
        match self
            .paired_host_request(DaemonRequest::PairedHostForget {
                host_id,
                expected_generation,
            })
            .await?
        {
            DaemonResponse::PairedHostForgetOk => Ok(()),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_reconcile(
        &self,
    ) -> crate::paired_host::service::Result<crate::paired_host::account_reconcile::ReconcileReport>
    {
        match self
            .paired_host_request(DaemonRequest::PairedHostReconcile)
            .await?
        {
            DaemonResponse::PairedHostReconcileOk { report } => Ok(report),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// Hands the account session to the daemon: signing in pairs every machine of the account.
    /// `session_token: None` clears the session; `forget_account_hosts` drops account-sourced
    /// paired hosts for `account_origin` on explicit sign-out.
    pub async fn paired_host_adopt_account_session(
        &self,
        account_origin: String,
        session_token: Option<String>,
        forget_account_hosts: bool,
    ) -> crate::paired_host::service::Result<crate::paired_host::account_reconcile::ReconcileReport>
    {
        match self
            .paired_host_request(DaemonRequest::PairedHostAdoptAccountSession {
                account_origin,
                session_token,
                forget_account_hosts,
            })
            .await?
        {
            DaemonResponse::PairedHostReconcileOk { report } => Ok(report),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_redeem_grant(
        &self,
        request: crate::paired_host::service::RedeemGrantRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        self.redeem_grant(request, false).await
    }
    /// [`Self::paired_host_redeem_grant`] for a grant issued to the account session saved on
    /// this machine: refused `ACCOUNT_SESSION_ENDED` once that session has ended.
    pub async fn paired_host_redeem_saved_session_grant(
        &self,
        request: crate::paired_host::service::RedeemGrantRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        self.redeem_grant(request, true).await
    }
    async fn redeem_grant(
        &self,
        request: crate::paired_host::service::RedeemGrantRequest,
        saved_session: bool,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        match self
            .paired_host_request(DaemonRequest::PairedHostRedeemGrant {
                request,
                saved_session,
            })
            .await?
        {
            DaemonResponse::PairedHostPairOk { host } => Ok(host),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// The machine grant for the SSH login running this process (`ferryx-cli remote ssh-grant`).
    /// The connection goes through the uid-checked owner socket path, so a daemon socket owned
    /// by another user is refused before anything is sent.
    pub async fn remote_issue_ssh_grant(
        &self,
        attach_public_key: String,
    ) -> crate::paired_host::service::Result<crate::remote::auth::SshLoginGrant> {
        match self
            .paired_host_request(DaemonRequest::RemoteIssueSshGrant { attach_public_key })
            .await?
        {
            DaemonResponse::RemoteSshGrantOk { grant } => Ok(grant),
            DaemonResponse::Error {
                code: Some(code),
                message,
                ..
            } => Err(crate::paired_host::service::ServiceError::new(
                code, message,
            )),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_client_attach_public_key(
        &self,
    ) -> crate::paired_host::service::Result<String> {
        match self
            .paired_host_request(DaemonRequest::PairedHostClientAttachKey)
            .await?
        {
            DaemonResponse::PairedHostClientAttachKeyOk { public_key } => Ok(public_key),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    /// The runtime dir holding this client's data endpoint, where the owner's control endpoint
    /// lives (control-channel upgrade and the update-pending state).
    pub fn control_runtime_dir(&self) -> PathBuf {
        self.socket_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(ferryx_foundation::runtime_paths::get_runtime_dir)
    }

    pub fn epoch(&self) -> Option<u64> {
        *self.epoch.read()
    }

    pub fn validate_existing_socket_path(path: &Path) -> Result<(), IpcError> {
        #[cfg(feature = "local-split-qa")]
        {
            if let Some(forwarder) = Self::resolve_qa_forwarder_socket_path() {
                if path == forwarder {
                    return Ok(());
                }
            }
        }
        // `new_with_socket` is a dependency-injection hook used by tests and local harnesses
        // with arbitrary temporary UDS paths. Section-9 trust requirements govern the fixed
        // production runtime endpoint, so do not impose `/tmp/ferryx-{uid}` directory-mode
        // semantics on unrelated injected sockets.
        if path != get_socket_path() {
            return Ok(());
        }
        validate_runtime_socket_path(path).map_err(daemon_socket_trust_error)
    }

    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub fn validate_existing_socket_path_for_uid(
        path: &Path,
        expected_uid: libc::uid_t,
    ) -> Result<(), IpcError> {
        crate::daemon::runtime_fs::validate_runtime_socket_path_for_uid(path, expected_uid)
            .map_err(daemon_socket_trust_error)
    }

    #[cfg(unix)]
    pub async fn connect_socket(path: &Path) -> Result<DaemonStream, std::io::Error> {
        DaemonStream::connect(path).await
    }

    #[cfg(not(unix))]
    pub async fn connect_socket(path: &Path) -> Result<DaemonStream, std::io::Error> {
        let path = path.to_path_buf();
        let port_str =
            ferryx_foundation::blocking::run_blocking(move || Ok(fs::read_to_string(&path)))
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))??;
        let port: u16 = port_str
            .trim()
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        DaemonStream::connect(format!("127.0.0.1:{port}")).await
    }

    #[cfg(feature = "local-split-qa")]
    pub fn resolve_qa_forwarder_socket_path_from(
        forwarder_override: Option<&Path>,
        data_dir: Option<&Path>,
        runtime_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        let path = forwarder_override?;
        let data_path = data_dir?;
        let _runtime_path = runtime_dir?;

        let parent = path.parent()?;
        let Ok(canonical_parent) = parent.canonicalize() else {
            return None;
        };
        let Ok(canonical_data) = data_path.canonicalize() else {
            return None;
        };

        let Some(profile_dir) = canonical_data.parent() else {
            return None;
        };
        if profile_dir == Path::new("/") || !canonical_parent.starts_with(profile_dir) {
            return None;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = fs::metadata(&canonical_parent) else {
                return None;
            };
            let current_uid = unsafe { libc::getuid() };
            if meta.uid() != current_uid {
                return None;
            }
            if let Ok(symlink_meta) = fs::symlink_metadata(&path) {
                if symlink_meta.file_type().is_symlink() || symlink_meta.uid() != current_uid {
                    return None;
                }
            }
        }

        #[cfg(not(unix))]
        {
            if !canonical_parent.exists() {
                return None;
            }
        }

        Some(path.to_path_buf())
    }

    #[cfg(feature = "local-split-qa")]
    pub fn resolve_qa_forwarder_socket_path() -> Option<PathBuf> {
        let forwarder_raw = std::env::var_os("FERRYX_FORWARDER_SOCKET")?;
        if forwarder_raw.is_empty() {
            return None;
        }
        let data_raw = std::env::var_os("FERRYX_DATA_DIR")?;
        let runtime_raw = std::env::var_os("FERRYX_RUNTIME_DIR")?;

        Self::resolve_qa_forwarder_socket_path_from(
            Some(Path::new(&forwarder_raw)),
            Some(Path::new(&data_raw)),
            Some(Path::new(&runtime_raw)),
        )
    }

    pub fn resolve_default_socket_path() -> PathBuf {
        #[cfg(feature = "local-split-qa")]
        {
            if let Some(forwarder) = Self::resolve_qa_forwarder_socket_path() {
                return forwarder;
            }
        }
        get_socket_path()
    }

    pub fn upgrade_rpc_client(&self) -> Self {
        Self {
            socket_path: self.socket_path.clone(),
            connection: Arc::new(Mutex::new(None)),
            request_connections: Arc::new(ConnectionPool::new(REQUEST_CONNECTION_POOL_SIZE)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(ConnectionPool::new(SPAWN_CONNECTION_POOL_SIZE)),
            remote_connections: Arc::clone(&self.remote_connections),
            local_connections: Arc::clone(&self.local_connections),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::clone(&self.upgrade_requested),
            upgrade_retry_after: Arc::clone(&self.upgrade_retry_after),
            local_control_verified: Arc::clone(&self.local_control_verified),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: self.existing_only,
            lifecycle: std::marker::PhantomData,
        }
    }

    /// Why an existing-only client reached no endpoint. Only an absent socket or one nothing
    /// listens on (connection refused) means no daemon (`HostUnavailable`); a socket that fails
    /// the trust check or refuses access (`ErrorKind::PermissionDenied`) returns
    /// [`IpcErrorCode::DaemonAccessDenied`] so callers fail fast and never tell the user to start
    /// the daemon.
    pub async fn existing_only_absence(&self) -> IpcError {
        enum ProbeOutcome {
            NotFound,
            PermissionDenied,
            Untrusted,
            Present,
        }
        let socket_path = self.socket_path.clone();
        let probe = ferryx_foundation::blocking::run_blocking(move || {
            let outcome = match fs::symlink_metadata(&socket_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ProbeOutcome::NotFound
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    ProbeOutcome::PermissionDenied
                }
                Err(_) => ProbeOutcome::Untrusted,
                Ok(_) if Self::validate_existing_socket_path(&socket_path).is_err() => {
                    ProbeOutcome::Untrusted
                }
                Ok(_) => ProbeOutcome::Present,
            };
            Ok(outcome)
        })
        .await
        .unwrap_or(ProbeOutcome::Untrusted);
        match probe {
            ProbeOutcome::NotFound => IpcError::new(
                IpcErrorCode::HostUnavailable,
                EXISTING_ONLY_NO_DAEMON_MESSAGE,
            ),
            ProbeOutcome::PermissionDenied => IpcError::new(
                IpcErrorCode::DaemonAccessDenied,
                EXISTING_ONLY_ACCESS_DENIED_MESSAGE,
            ),
            ProbeOutcome::Untrusted => IpcError::new(
                IpcErrorCode::DaemonAccessDenied,
                EXISTING_ONLY_UNREACHABLE_MESSAGE,
            ),
            ProbeOutcome::Present => Self::existing_only_connect_outcome(
                Self::connect_socket(&self.socket_path)
                    .await
                    .err()
                    .map(|error| error.kind()),
            ),
        }
    }

    /// What an existing-only client reports for a socket that exists, from how connecting to it
    /// failed (`None`: it connected, yet the daemon did not answer as one).
    pub fn existing_only_connect_outcome(failure: Option<std::io::ErrorKind>) -> IpcError {
        match failure {
            Some(std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
                IpcError::new(
                    IpcErrorCode::HostUnavailable,
                    EXISTING_ONLY_NO_DAEMON_MESSAGE,
                )
            }
            Some(std::io::ErrorKind::PermissionDenied) => IpcError::new(
                IpcErrorCode::DaemonAccessDenied,
                EXISTING_ONLY_ACCESS_DENIED_MESSAGE,
            ),
            _ => IpcError::new(
                IpcErrorCode::HostUnavailable,
                EXISTING_ONLY_UNREACHABLE_MESSAGE,
            ),
        }
    }

    pub async fn try_connect_existing_socket(&self) -> Result<DaemonStream, std::io::Error> {
        let socket_path = self.socket_path.clone();
        let target: Result<PathBuf, std::io::Error> =
            ferryx_foundation::blocking::run_blocking(move || {
                let resolved = match fs::symlink_metadata(&socket_path) {
                    Ok(_) => match Self::validate_existing_socket_path(&socket_path) {
                        Ok(()) => Ok(socket_path),
                        Err(error) => Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            error.message,
                        )),
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        Err(error)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // A daemon from before the rename serves only /tmp/rorca-{uid}: reach it
                        // there instead of reporting it busy, until it is upgraded.
                        #[cfg(unix)]
                        if socket_path == get_socket_path() {
                            if let Some(legacy) =
                                crate::daemon::runtime_fs::legacy_owner_socket_path()
                            {
                                if crate::daemon::runtime_fs::validate_runtime_socket_path(&legacy)
                                    .is_ok()
                                {
                                    return Ok(Ok(legacy));
                                }
                            }
                        }
                        Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "daemon socket not found or invalid",
                        ))
                    }
                    Err(error) => Err(error),
                };
                Ok(resolved)
            })
            .await
            .map_err(|error| std::io::Error::other(error.message))?;
        let target_path = target?;
        Self::connect_socket(&target_path).await
    }

    /// Connects to an existing daemon endpoint with bounded exponential backoff up to `wait`.
    /// Fails fast on `ErrorKind::PermissionDenied` BEFORE sleeping so access-denied endpoints
    /// never wait out the 30-second restart tolerance window.
    pub async fn wait_for_existing_daemon(&self, wait: Duration) -> Result<DaemonStream, IpcError> {
        let deadline = tokio::time::Instant::now() + wait;
        let mut backoff = RESTART_BACKOFF_INITIAL;
        loop {
            match self.try_connect_existing_socket().await {
                Ok(stream) => return Ok(stream),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(self.existing_only_absence().await);
                }
                Err(_) => {}
            }
            let now = tokio::time::Instant::now();
            if wait.is_zero() || now >= deadline {
                return Err(self.existing_only_absence().await);
            }
            let remaining = deadline.saturating_duration_since(now);
            tokio::time::sleep(backoff.min(remaining)).await;
            backoff = next_restart_backoff(backoff);
        }
    }

    /// Waits for a supervised daemon to publish its endpoint, then connects exactly once.
    ///
    /// A supervised daemon has no readiness pipe to read: the agent owns the process, so the socket
    /// becoming connectable is the only observable signal. The wait is bounded, so a refused or
    /// crashed agent reports an error instead of hanging the GUI. Fails fast on PermissionDenied.
    pub async fn wait_for_supervised_daemon(
        &self,
        timeout: Duration,
    ) -> Result<DaemonStream, IpcError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut backoff = RESTART_BACKOFF_INITIAL;
        loop {
            match self.try_connect_existing_socket().await {
                Ok(stream) => return Ok(stream),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(self.existing_only_absence().await);
                }
                Err(_) => {}
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(IpcError::new(
                    IpcErrorCode::InternalError,
                    "Timed out waiting for the supervised daemon to publish its endpoint"
                        .to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            tokio::time::sleep(backoff.min(remaining)).await;
            backoff = next_restart_backoff(backoff);
        }
    }

    /// Connects and handshakes, re-reading the published pair when the attempt that failed
    /// read a pair that straddles two boots, and honoring `existing_only` restart wait budgets
    /// with bounded exponential backoff on transient handshake/retirement failures.
    ///
    /// The daemon writes its token before it publishes its port, so a reader that reads the token
    /// first and the port second either presents the credential that belongs to the port it
    /// connected to, or presents one that boot rejects. The rejected attempt is never reported as
    /// a request failure, because re-reading both halves is what makes the pair coherent again.
    pub async fn connect_and_handshake(&self) -> Result<ActiveConnection, IpcError> {
        let mut retirement_deadline: Option<tokio::time::Instant> = None;
        let restart_deadline = self
            .existing_only
            .filter(|wait| !wait.is_zero())
            .map(|wait| tokio::time::Instant::now() + wait);
        let mut refreshed_pair = false;
        let mut backoff = RESTART_BACKOFF_INITIAL;
        loop {
            let active_deadline = match (retirement_deadline, restart_deadline) {
                (Some(r), Some(w)) => Some(r.max(w)),
                (Some(r), None) => Some(r),
                (None, Some(w)) => Some(w),
                (None, None) => None,
            };
            let outcome = if let Some(deadline) = retirement_deadline {
                if tokio::time::Instant::now() >= deadline {
                    return Err(IpcError::new(
                        IpcErrorCode::HostUnavailable,
                        "Daemon handover handshake timed out",
                    ));
                }
                tokio::time::timeout_at(deadline, self.connect_and_handshake_once())
                    .await
                    .map_err(|_| {
                        IpcError::new(
                            IpcErrorCode::HostUnavailable,
                            "Daemon handover handshake timed out",
                        )
                    })?
            } else {
                self.connect_and_handshake_once().await
            };
            match outcome {
                Err(error) if error.code == IpcErrorCode::DaemonAccessDenied => {
                    return Err(error);
                }
                Err(error) if transport_pair_is_stale(&error) => {
                    if let Some(deadline) = restart_deadline {
                        let now = tokio::time::Instant::now();
                        if now < deadline {
                            let remaining = deadline.saturating_duration_since(now);
                            tokio::time::sleep(backoff.min(remaining)).await;
                            backoff = next_restart_backoff(backoff);
                            continue;
                        }
                    } else if !refreshed_pair {
                        refreshed_pair = true;
                        continue;
                    }
                    return Err(error);
                }
                Err(error)
                    if error
                        .details
                        .as_ref()
                        .is_some_and(|details| details["type"] == "daemonRetired") =>
                {
                    let wait_for_retire = self
                        .existing_only
                        .unwrap_or(Duration::from_secs(5))
                        .max(Duration::from_secs(5));
                    let deadline = *retirement_deadline
                        .get_or_insert_with(|| tokio::time::Instant::now() + wait_for_retire);
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(IpcError::new(
                            IpcErrorCode::HostUnavailable,
                            "Daemon handover handshake timed out",
                        ));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    tokio::time::sleep(backoff.min(remaining)).await;
                    backoff = next_restart_backoff(backoff);
                }
                Err(error)
                    if error.code == IpcErrorCode::IoError
                        && active_deadline.is_some_and(|d| tokio::time::Instant::now() < d) =>
                {
                    if let Some(deadline) = active_deadline {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        tokio::time::sleep(backoff.min(remaining)).await;
                        backoff = next_restart_backoff(backoff);
                    }
                }
                outcome => return outcome,
            }
        }
    }

    /// One attempt: the credential is read before the port is, so the token presented can never be
    /// newer than the port it is presented to.
    async fn connect_and_handshake_once(&self) -> Result<ActiveConnection, IpcError> {
        let result = self.connect_and_handshake_attempt().await;
        if let Err(error) = &result {
            L::report_daemon_busy(error).await;
        }
        result
    }

    async fn connect_and_handshake_attempt(&self) -> Result<ActiveConnection, IpcError> {
        let credential = read_transport_token_for(&self.socket_path);
        let stream = L::connect_or_spawn(self).await?;
        // A port was published but the credential that authenticates it was not on disk when it
        // was read: the same straddled pair a rejection reports, so re-read both halves instead of
        // connecting with a token that cannot belong to this port.
        #[cfg(not(unix))]
        let credential = Some(credential.ok_or_else(|| {
            transport_pair_stale_error(
                "daemon transport token was not published when its port was read",
            )
        })?);
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let handshake = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: credential.clone(),
        };
        let mut json = serde_json::to_string(&handshake).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Handshake serialization failed: {e}"),
            )
        })?;
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Handshake write failed: {e}"),
            )
        })?;
        write_half.flush().await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Handshake flush failed: {e}"),
            )
        })?;

        let mut line = String::new();
        // The endpoint accepted but sent no frame within the handshake wait: the owner is
        // classified, and a live or unidentifiable one is reported busy rather than as an I/O
        // failure. Nothing is started, reloaded or killed on this path.
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
        let Ok(read) = read else {
            return Err(L::classify_silent_handshake(&self.socket_path).await);
        };
        let bytes_read = read.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Handshake read failed: {e}"))
        })?;
        if bytes_read == 0 || line.trim().is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::IoError,
                "Handshake failed: daemon disconnected unexpectedly",
            ));
        }

        let hs_resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Handshake parse failed: {e}"),
            )
        })?;
        // A data connection is admitted only at an equal DAEMON_PROTOCOL_VERSION; no old-wire codec
        // is built. Every cross-version operation goes through the frozen control channel.
        match hs_resp {
            DaemonResponse::HandshakeOk {
                version,
                epoch,
                binary_mtime_ms,
                daemon_version,
                capabilities,
                ..
            } => {
                if version != DAEMON_PROTOCOL_VERSION && self.existing_only.is_some() {
                    return Err(existing_only_mismatch());
                }
                if version != DAEMON_PROTOCOL_VERSION {
                    // Never Shutdown, terminate, retarget or spawn over a live owner of another
                    // protocol: report the pending update and leave the old owner running.
                    drop(reader);
                    drop(write_half);
                    return Err(L::enter_update_pending(self, daemon_version).await);
                }
                *self.epoch.write() = Some(epoch);
                *self.capability_cache.write() = Some((epoch, capabilities.clone()));
                if self.existing_only.is_none() {
                    L::trigger_upgrade_if_stale(self, daemon_version, binary_mtime_ms);
                }
                Ok(ActiveConnection {
                    capabilities,
                    reader,
                    writer: write_half,
                })
            }
            DaemonResponse::ProtocolMismatch { .. } if self.existing_only.is_some() => {
                Err(existing_only_mismatch())
            }
            DaemonResponse::ProtocolMismatch { .. } => {
                drop(reader);
                drop(write_half);
                Err(L::enter_update_pending(self, None).await)
            }
            DaemonResponse::Error { message, code, .. } => {
                Err(handshake_error_for_response(message, code.as_deref()))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected handshake response from daemon",
            )),
        }
    }

    /// Validates `supervisorId` on a request against the daemon's `supervisorBotsV1`
    /// capability: omits `"default"` for older daemons, refuses non-default bots locally with
    /// `SUPERVISOR_DAEMON_TOO_OLD`, and keeps explicit `"default"` / `<bot>` for `supervisorBotsV1`.
    async fn prepare_supervisor_bot_request(
        &self,
        req: &mut DaemonRequest,
    ) -> Result<(), IpcError> {
        let Some(bot_id) = req.supervisor_id().map(str::to_owned) else {
            return Ok(());
        };
        if !self
            .supports_capability(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY)
            .await?
        {
            if bot_id != ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID {
                return Err(IpcError::new(
                    IpcErrorCode::Custom("SUPERVISOR_DAEMON_TOO_OLD".into()),
                    format!(
                        "The running Ferryx daemon does not support supervisor bot '{bot_id}'; restart the daemon to update it"
                    ),
                ));
            }
            req.set_supervisor_id(None);
        }
        Ok(())
    }

    pub async fn send_request(&self, mut req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        // A request answered only after a model turn (or parked until a wait timeout) would hold a
        // pool permit until it ends.
        if answered_after_a_turn(&req) || parks_until_its_timeout(&req) {
            return self.send_request_one_shot(req).await;
        }
        self.prepare_supervisor_bot_request(&mut req).await?;
        if carries_launch_profile(&req) {
            return self.send_with_launch_profile(req).await;
        }
        self.send_on_request_pool(req).await
    }

    /// An older daemon drops a launch profile it does not know and would start the pane without
    /// its restrictions, so the profile is sent only on a connection that advertises it.
    async fn send_with_launch_profile(
        &self,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        let capability = crate::daemon::protocol::AGENT_LAUNCH_PROFILE_CAPABILITY;
        self.negotiated_optional_request(capability, request)
            .await?
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::Unsupported,
                    format!("The running Ferryx daemon does not support {capability}"),
                )
            })
    }

    /// Runs one `remoteDesktopAgentV1` operation locally (`host: None`) or on a paired host
    /// (`host: Some`). Uses a one-shot daemon socket so long `waitScreenChange` calls never stall
    /// unrelated requests on the shared daemon connection.
    pub async fn remote_desktop_agent(
        &self,
        host: Option<String>,
        controller_id: String,
        controller_label: String,
        op: crate::daemon::protocol::RdAgentOp,
    ) -> Result<serde_json::Value, IpcError> {
        let reply = self
            .send_request_one_shot(DaemonRequest::RemoteDesktopAgent {
                host,
                controller_id,
                controller_label,
                op,
            })
            .await?;
        match reply {
            DaemonResponse::RemoteDesktopAgentOk { value } => Ok(value),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let err = IpcError::new(
                    IpcErrorCode::Custom(code.unwrap_or_else(|| "RD_AGENT_ERROR".into())),
                    message,
                );
                Err(match details {
                    Some(details) => err.with_details(details),
                    None => err,
                })
            }
            _ => Err(IpcError::internal(
                "Unexpected daemon response for RemoteDesktopAgent",
            )),
        }
    }

    /// Runs one `remoteDesktopShareV1` operation locally (`host: None`) or on a paired host.
    pub async fn remote_desktop_share(
        &self,
        host: Option<String>,
        op: crate::daemon::protocol::RdShareOp,
    ) -> Result<serde_json::Value, IpcError> {
        let reply = self
            .negotiated_optional_request(
                crate::daemon::protocol::REMOTE_DESKTOP_SHARE_CAPABILITY,
                DaemonRequest::RemoteDesktopShare { host, op },
            )
            .await?
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::DaemonUpgradeRequired,
                    "The running Ferryx daemon predates remote desktop shares; they work after the daemon restarts",
                )
            })?;
        match reply {
            DaemonResponse::RemoteDesktopShareOk { value } => Ok(value),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let err = IpcError::new(
                    IpcErrorCode::Custom(code.unwrap_or_else(|| "INTERNAL_ERROR".into())),
                    message,
                );
                Err(match details {
                    Some(details) => err.with_details(details),
                    None => err,
                })
            }
            _ => Err(IpcError::internal(
                "Unexpected daemon response for RemoteDesktopShare",
            )),
        }
    }

    /// Negotiate on the very connection that sends the optional operation. A predecessor
    /// may omit or refuse the capability query; it never receives an unknown enum variant.
    /// No reconnect/retry after negotiation: a handover must negotiate with the new peer.
    ///
    /// The connection carrying the query is the connection that writes the request, so a
    /// peer that answers with its real capability set is the peer the request reaches.
    async fn negotiated_optional_request(
        &self,
        required: &str,
        mut request: DaemonRequest,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        let mut conn = self.connect_and_handshake().await?;
        if conn.needs_capability_fallback(required) {
            let query = DaemonRequest::GetCapabilities;
            let capabilities = match conn
                .request(&query)
                .await
                .map_err(|error| error.into_ipc_error(&query, false))?
            {
                DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                DaemonResponse::Error { .. } => return Ok(None),
                _ => {
                    return Err(IpcError::internal(
                        "Unexpected daemon capabilities response",
                    ))
                }
            };
            conn.merge_capabilities(capabilities);
        }
        if !conn.has_capability(required) {
            return Ok(None);
        }
        if let Some(bot_id) = request.supervisor_id().map(str::to_owned) {
            let bots_cap = ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY;
            if conn.needs_capability_fallback(bots_cap) {
                let query = DaemonRequest::GetCapabilities;
                if let DaemonResponse::CapabilitiesOk { capabilities } = conn
                    .request(&query)
                    .await
                    .map_err(|error| error.into_ipc_error(&query, false))?
                {
                    conn.merge_capabilities(capabilities);
                }
            }
            if !conn.has_capability(bots_cap) {
                if bot_id != ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom("SUPERVISOR_DAEMON_TOO_OLD".into()),
                        format!(
                            "The running Ferryx daemon does not support supervisor bot '{bot_id}'; restart the daemon to update it"
                        ),
                    ));
                }
                request.set_supervisor_id(None);
            }
        }
        conn.request(&request)
            .await
            .map(Some)
            .map_err(|error| error.into_ipc_error(&request, true))
    }

    pub async fn lane_lifecycle(
        &self,
        operation: String,
        body: serde_json::Value,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        self.lane_lifecycle_for(operation, body, None).await
    }

    pub async fn lane_lifecycle_for(
        &self,
        operation: String,
        body: serde_json::Value,
        supervisor_id: Option<String>,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        self.negotiated_optional_request(
            crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY,
            DaemonRequest::LaneLifecycle {
                operation,
                body,
                supervisor_id,
            },
        )
        .await
    }

    /// One team-machine request on a connection that first confirms the daemon advertises
    /// `kind`'s capability. An older daemon is reported as `DAEMON_UPGRADE_REQUIRED` and never
    /// receives a variant it cannot parse.
    async fn team_machine_request(
        &self,
        kind: TeamMachineRequestKind,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        self.negotiated_optional_request(kind.capability(), request)
            .await?
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::DaemonUpgradeRequired,
                    format!(
                        "The running Ferryx daemon predates {}; it works after the daemon restarts",
                        kind.wire_type()
                    ),
                )
            })
    }

    /// Takes or renews a workload window lease (`ferryx run --window`).
    pub async fn workload_window_acquire(
        &self,
        request: crate::daemon::protocol::WorkloadWindowAcquireReq,
    ) -> Result<crate::daemon::protocol::WorkloadWindowResp, IpcError> {
        match self
            .team_machine_request(
                TeamMachineRequestKind::WorkloadWindowAcquire,
                DaemonRequest::WorkloadWindowAcquire { request },
            )
            .await?
        {
            DaemonResponse::WorkloadWindowOk { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// Gives a workload window lease back.
    pub async fn workload_window_release(
        &self,
        request: crate::daemon::protocol::WorkloadWindowReleaseReq,
    ) -> Result<crate::daemon::protocol::WorkloadWindowResp, IpcError> {
        match self
            .team_machine_request(
                TeamMachineRequestKind::WorkloadWindowRelease,
                DaemonRequest::WorkloadWindowRelease { request },
            )
            .await?
        {
            DaemonResponse::WorkloadWindowOk { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// One request on its own fresh connection, dropped afterwards: a long reference-chat
    /// mutation never holds the shared general or interactive connection. A retry-safe request
    /// or pre-write failure reconnects (honoring `existing_only` restart backoff); a mutation
    /// that may have been delivered is NEVER auto-replayed.
    pub async fn send_request_one_shot(
        &self,
        mut req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        self.prepare_supervisor_bot_request(&mut req).await?;
        if carries_launch_profile(&req) {
            return self.send_with_launch_profile(req).await;
        }
        let retry_safe = request_is_retry_safe(&req);
        let restart_deadline = if retry_safe {
            self.existing_only
                .filter(|wait| !wait.is_zero())
                .map(|wait| tokio::time::Instant::now() + wait)
        } else {
            None
        };
        let mut backoff = RESTART_BACKOFF_INITIAL;
        let mut conn = self.connect_and_handshake().await?;
        match conn.request(&req).await {
            Ok(resp) => Ok(resp),
            Err(error) if !error.may_have_been_delivered || retry_safe => {
                if let Some(deadline) = restart_deadline {
                    let mut last_error = error.into_ipc_error(&req, false);
                    loop {
                        if !Self::is_retryable_restart_error(&last_error) {
                            return Err(last_error);
                        }
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            return Err(last_error);
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        tokio::time::sleep(backoff.min(remaining)).await;
                        backoff = next_restart_backoff(backoff);
                        let mut fresh = match self.connect_and_handshake().await {
                            Ok(fresh) => fresh,
                            Err(err) => {
                                if !Self::is_retryable_restart_error(&err) {
                                    return Err(err);
                                }
                                last_error = err;
                                continue;
                            }
                        };
                        match fresh.request(&req).await {
                            Ok(resp) => return Ok(resp),
                            Err(err) => {
                                last_error = err.into_ipc_error(&req, false);
                            }
                        }
                    }
                } else {
                    let mut fresh = self.connect_and_handshake().await?;
                    fresh
                        .request(&req)
                        .await
                        .map_err(|error| error.into_ipc_error(&req, !retry_safe))
                }
            }
            Err(error) => Err(error.into_ipc_error(&req, true)),
        }
    }

    fn is_retryable_restart_error(error: &IpcError) -> bool {
        matches!(
            error.code,
            IpcErrorCode::IoError | IpcErrorCode::HostUnavailable
        )
    }

    /// Tunnel requests get a fresh connection and exactly one delivery attempt.
    /// Reconnection/retry of a tunnel belongs to its daemon registry, not this client.
    async fn tunnel_request(&self, request: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let mut connection = self.connect_and_handshake().await?;
        connection
            .request(&request)
            .await
            .map_err(|error| error.into_ipc_error(&request, true))
    }

    pub async fn tunnel_start(
        &self,
        request: TunnelStartRequest,
    ) -> Result<TunnelStartResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelStart { request })
            .await?
        {
            DaemonResponse::SshTunnelStart { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_stop(
        &self,
        request: TunnelStopRequest,
    ) -> Result<TunnelStopResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelStop { request })
            .await?
        {
            DaemonResponse::SshTunnelStop { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_list(&self) -> Result<TunnelListResponse, IpcError> {
        match self.tunnel_request(DaemonRequest::SshTunnelList).await? {
            DaemonResponse::SshTunnelList { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_invalidate_host(
        &self,
        request: TunnelInvalidateHostRequest,
    ) -> Result<TunnelInvalidateHostResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelInvalidateHost { request })
            .await?
        {
            DaemonResponse::SshTunnelInvalidateHost { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_specs_save(
        &self,
        request: TunnelSpecsSaveRequest,
    ) -> Result<TunnelSpecsSaveResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelSpecsSave { request })
            .await?
        {
            DaemonResponse::SshTunnelSpecsSave { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_specs_reset(&self) -> Result<TunnelSpecsResetResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelSpecsReset)
            .await?
        {
            DaemonResponse::SshTunnelSpecsReset { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_forget_host(
        &self,
        request: TunnelForgetHostRequest,
    ) -> Result<TunnelForgetHostResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelForgetHost { request })
            .await?
        {
            DaemonResponse::SshTunnelForgetHost { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// Interactive requests (keystroke writes, resizes) use a dedicated connection so
    /// a long-running request on the shared connection (e.g. a Spawn holding it for
    /// blocking canonicalize + PTY startup) cannot stall queued keystrokes.
    fn remote_connection_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<RemoteSessionSlot>, IpcError> {
        let mut map = self.remote_connections.lock();
        if let Some(slot) = map.get(session_id) {
            if slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Remote session {session_id} is closed"),
                ));
            }
            slot.active_refs.fetch_add(1, Ordering::SeqCst);
            return Ok(Arc::clone(slot));
        }
        let slot = Arc::new(RemoteSessionSlot {
            connection: Mutex::new(None),
            permits: parking_lot::Mutex::new(ClientQueuePermits {
                allocated_entries: 0,
                allocated_bytes: 0,
            }),
            active_refs: std::sync::atomic::AtomicUsize::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        map.insert(session_id.to_string(), Arc::clone(&slot));
        Ok(slot)
    }

    pub fn remove_remote_connection_for_session(&self, session_id: &str) {
        let mut map = self.remote_connections.lock();
        if let Some(slot) = map.get(session_id) {
            slot.closed.store(true, Ordering::SeqCst);
            if slot.active_refs.load(Ordering::SeqCst) == 0 {
                map.remove(session_id);
            }
        }
    }

    pub fn local_connection_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<LocalSessionSlot>, IpcError> {
        let mut map = self.local_connections.lock();
        if let Some(slot) = map.get(session_id) {
            if slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Session {session_id} is closed"),
                ));
            }
            slot.active_refs.fetch_add(1, Ordering::SeqCst);
            return Ok(Arc::clone(slot));
        }
        let slot = Arc::new(LocalSessionSlot {
            connection: Mutex::new(None),
            active_refs: std::sync::atomic::AtomicUsize::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        map.insert(session_id.to_string(), Arc::clone(&slot));
        Ok(slot)
    }

    pub fn remove_local_connection_for_session(&self, session_id: &str) {
        self.local_control_verified.lock().remove(session_id);
        let mut map = self.local_connections.lock();
        if let Some(slot) = map.get(session_id) {
            slot.closed.store(true, Ordering::SeqCst);
            if slot.active_refs.load(Ordering::SeqCst) == 0 {
                map.remove(session_id);
            }
        }
    }

    pub async fn send_interactive_request(
        &self,
        req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        if let DaemonRequest::RemoteWrite { ref session_id, .. }
        | DaemonRequest::RemoteResize { ref session_id, .. } = req
        {
            let session_slot = self.remote_connection_for_session(session_id)?;

            struct ActiveRefGuard<'a, L> {
                client: &'a DaemonClient<L>,
                session_id: String,
                slot: Arc<RemoteSessionSlot>,
            }
            impl<'a, L> Drop for ActiveRefGuard<'a, L> {
                fn drop(&mut self) {
                    let prev = self.slot.active_refs.fetch_sub(1, Ordering::SeqCst);
                    if prev == 1 && self.slot.closed.load(Ordering::SeqCst) {
                        let mut map = self.client.remote_connections.lock();
                        if let Some(cur) = map.get(&self.session_id) {
                            if Arc::ptr_eq(cur, &self.slot) {
                                map.remove(&self.session_id);
                            }
                        }
                    }
                }
            }
            let _ref_guard = ActiveRefGuard {
                client: self,
                session_id: session_id.clone(),
                slot: Arc::clone(&session_slot),
            };

            let req_bytes = match req {
                DaemonRequest::RemoteWrite { ref data, .. } => data.len(),
                _ => 32,
            };

            {
                let mut permits = session_slot.permits.lock();
                if permits.allocated_entries >= CLIENT_MAX_PENDING_OPERATIONS
                    || permits.allocated_bytes + req_bytes > CLIENT_MAX_PENDING_BYTES
                {
                    return Err(IpcError::internal(
                        "Remote control queue is full; input was not queued",
                    )
                    .with_details(serde_json::json!({
                        "kind": "busy",
                        "inputWritten": false,
                    })));
                }
                permits.allocated_entries += 1;
                permits.allocated_bytes += req_bytes;
            }

            struct PermitGuard {
                slot: Arc<RemoteSessionSlot>,
                bytes: usize,
            }
            impl Drop for PermitGuard {
                fn drop(&mut self) {
                    let mut p = self.slot.permits.lock();
                    p.allocated_entries = p.allocated_entries.saturating_sub(1);
                    p.allocated_bytes = p.allocated_bytes.saturating_sub(self.bytes);
                }
            }
            let _permit_guard = PermitGuard {
                slot: Arc::clone(&session_slot),
                bytes: req_bytes,
            };

            let mut slot = session_slot.connection.lock().await;
            if session_slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    "Remote session is closed",
                ));
            }

            let mut conn = slot.take();
            if conn.is_none() {
                conn = Some(self.connect_and_handshake().await?);
            }
            let mut active = conn.expect("connected");
            let timeout = Self::REMOTE_CONTROL_OUTER_TIMEOUT;
            let res = active.request_with_timeout(&req, timeout).await;
            return match res {
                Ok(reply) => {
                    *slot = Some(active);
                    Ok(reply)
                }
                Err(error) => Err(error.into_ipc_error(&req, true)),
            };
        }

        if let DaemonRequest::Write { ref session_id, .. }
        | DaemonRequest::PasteWrite { ref session_id, .. }
        | DaemonRequest::BeginPaste { ref session_id }
        | DaemonRequest::CancelPaste { ref session_id, .. }
        | DaemonRequest::Resize { ref session_id, .. }
        | DaemonRequest::RemoteSessionDetails { ref session_id } = req
        {
            // Per-session connection slots for local Write/Resize isolate
            // cross-session head-of-line blocking (e.g. one stalled local session
            // does not hold a shared mutex for up to 15s and block other sessions).
            // Note explicitly: this isolation fixes cross-session HOL only; the
            // affected session may still overflow or stall during its own 15s timeout.
            // Mutating operations maintain strict at-most-once delivery without retries.
            let session_slot = self.local_connection_for_session(session_id)?;

            struct LocalActiveRefGuard<'a, L> {
                client: &'a DaemonClient<L>,
                session_id: String,
                slot: Arc<LocalSessionSlot>,
            }
            impl<'a, L> Drop for LocalActiveRefGuard<'a, L> {
                fn drop(&mut self) {
                    let prev = self.slot.active_refs.fetch_sub(1, Ordering::SeqCst);
                    if prev == 1 && self.slot.closed.load(Ordering::SeqCst) {
                        let mut map = self.client.local_connections.lock();
                        if let Some(cur) = map.get(&self.session_id) {
                            if Arc::ptr_eq(cur, &self.slot) {
                                map.remove(&self.session_id);
                            }
                        }
                    }
                }
            }
            let _ref_guard = LocalActiveRefGuard {
                client: self,
                session_id: session_id.clone(),
                slot: Arc::clone(&session_slot),
            };

            let mut slot = session_slot.connection.lock().await;
            if session_slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Session {session_id} is closed"),
                ));
            }

            let cached = slot.take();
            let reused = cached.is_some();
            let mut active = match cached {
                Some(active) => active,
                None => self.connect_and_handshake().await?,
            };
            let timeout = std::time::Duration::from_secs(15);
            let mut res = active.request_with_timeout(&req, timeout).await;
            // A failed first write accepted no request bytes and is safe to reconnect.
            // After any send, only replay-safe queries may retry: EOF does not prove
            // that a mutation was not executed.
            if reused
                && res.as_ref().is_err_and(|error| {
                    !error.may_have_been_delivered
                        || (request_is_retry_safe(&req) && error.peer_closed_before_reply)
                })
            {
                active = self.connect_and_handshake().await?;
                res = active.request_with_timeout(&req, timeout).await;
            }
            return match res {
                Ok(reply) => {
                    *slot = Some(active);
                    Ok(reply)
                }
                Err(error) => Err(error.into_ipc_error(&req, true)),
            };
        }

        self.send_on_connection(&self.interactive_connection, req)
            .await
    }

    async fn send_on_connection(
        &self,
        slot: &Arc<Mutex<Option<ActiveConnection>>>,
        req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        let mut conn_guard = slot.lock().await;
        let retry_safe = request_is_retry_safe(&req);
        let restart_deadline = if retry_safe {
            self.existing_only
                .filter(|wait| !wait.is_zero())
                .map(|wait| tokio::time::Instant::now() + wait)
        } else {
            None
        };

        // Take the connection out of the slot while awaiting the reply.
        // If this future is cancelled mid-request, `conn` is dropped, closing
        // the socket and preventing an unconsumed response from corrupting the pool.
        let active = conn_guard.take();
        if let Some(mut conn) = active {
            match conn.request(&req).await {
                Ok(resp) => {
                    *conn_guard = Some(conn);
                    return Ok(resp);
                }
                Err(error) => {
                    if !retry_safe && error.may_have_been_delivered {
                        return Err(error.into_ipc_error(&req, true));
                    }
                }
            }
        }

        let mut backoff = RESTART_BACKOFF_INITIAL;
        loop {
            let mut fresh_conn = match self.connect_and_handshake().await {
                Ok(conn) => conn,
                Err(error) => {
                    if let Some(deadline) = restart_deadline {
                        if Self::is_retryable_restart_error(&error) {
                            let now = tokio::time::Instant::now();
                            if now < deadline {
                                let remaining = deadline.saturating_duration_since(now);
                                tokio::time::sleep(backoff.min(remaining)).await;
                                backoff = next_restart_backoff(backoff);
                                continue;
                            }
                        }
                    }
                    return Err(error);
                }
            };
            match fresh_conn.request(&req).await {
                Ok(resp) => {
                    *conn_guard = Some(fresh_conn);
                    return Ok(resp);
                }
                Err(error) => {
                    let ipc_err = error.into_ipc_error(&req, !retry_safe);
                    if let Some(deadline) = restart_deadline {
                        if Self::is_retryable_restart_error(&ipc_err) {
                            let now = tokio::time::Instant::now();
                            if now < deadline {
                                let remaining = deadline.saturating_duration_since(now);
                                tokio::time::sleep(backoff.min(remaining)).await;
                                backoff = next_restart_backoff(backoff);
                                continue;
                            }
                        }
                    }
                    return Err(ipc_err);
                }
            }
        }
    }

    fn return_request_connection(&self, conn: ActiveConnection, checkout_gen: u64) {
        if self.request_connections.generation.load(Ordering::Acquire) != checkout_gen {
            return;
        }
        if let Ok(mut primary) = self.connection.try_lock() {
            if primary.is_none()
                && self.request_connections.generation.load(Ordering::Acquire) == checkout_gen
            {
                *primary = Some(conn);
                return;
            }
        }
        self.request_connections.put_idle(conn, checkout_gen);
    }

    async fn send_on_request_pool(&self, req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let _permit = self
            .request_connections
            .permits
            .acquire()
            .await
            .map_err(|_| IpcError::internal("Request connection pool closed"))?;
        let retry_safe = request_is_retry_safe(&req);
        let restart_deadline = if retry_safe {
            self.existing_only
                .filter(|wait| !wait.is_zero())
                .map(|wait| tokio::time::Instant::now() + wait)
        } else {
            None
        };

        // Pop an idle connection (from the request pool or unlocked primary slot) while awaiting
        // the reply so cancelling this future drops the socket instead of corrupting the pool.
        let (mut active, checkout_gen) = self.request_connections.take_idle();
        if active.is_none() {
            if let Ok(mut primary) = self.connection.try_lock() {
                active = primary.take();
            }
        }
        if let Some(mut conn) = active {
            match conn.request(&req).await {
                Ok(resp) => {
                    self.return_request_connection(conn, checkout_gen);
                    return Ok(resp);
                }
                Err(error) => {
                    if !retry_safe && error.may_have_been_delivered {
                        return Err(error.into_ipc_error(&req, true));
                    }
                }
            }
        }

        let mut backoff = RESTART_BACKOFF_INITIAL;
        loop {
            let fresh_gen = self.request_connections.current_generation();
            let mut fresh_conn = match self.connect_and_handshake().await {
                Ok(conn) => conn,
                Err(error) => {
                    if let Some(deadline) = restart_deadline {
                        if Self::is_retryable_restart_error(&error) {
                            let now = tokio::time::Instant::now();
                            if now < deadline {
                                let remaining = deadline.saturating_duration_since(now);
                                tokio::time::sleep(backoff.min(remaining)).await;
                                backoff = next_restart_backoff(backoff);
                                continue;
                            }
                        }
                    }
                    return Err(error);
                }
            };
            match fresh_conn.request(&req).await {
                Ok(resp) => {
                    self.return_request_connection(fresh_conn, fresh_gen);
                    return Ok(resp);
                }
                Err(error) => {
                    let ipc_err = error.into_ipc_error(&req, !retry_safe);
                    if let Some(deadline) = restart_deadline {
                        if Self::is_retryable_restart_error(&ipc_err) {
                            let now = tokio::time::Instant::now();
                            if now < deadline {
                                let remaining = deadline.saturating_duration_since(now);
                                tokio::time::sleep(backoff.min(remaining)).await;
                                backoff = next_restart_backoff(backoff);
                                continue;
                            }
                        }
                    }
                    return Err(ipc_err);
                }
            }
        }
    }

    async fn send_on_spawn_pool(&self, req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        if carries_launch_profile(&req) {
            return self.send_with_launch_profile(req).await;
        }
        let _permit = self
            .spawn_connections
            .permits
            .acquire()
            .await
            .map_err(|_| IpcError::internal("Spawn connection pool closed"))?;
        let retry_safe = request_is_retry_safe(&req);

        // Pop an idle connection while awaiting the reply so cancelling this future
        // drops the socket instead of leaving an unconsumed response in the pool.
        let (active, checkout_gen) = self.spawn_connections.take_idle();
        if let Some(mut conn) = active {
            match conn.request(&req).await {
                Ok(resp) => {
                    self.spawn_connections.put_idle(conn, checkout_gen);
                    return Ok(resp);
                }
                Err(error) => {
                    // Only pre-write failures (`!may_have_been_delivered`) or explicitly
                    // retry-safe requests may reconnect and retry; post-write drops return
                    // `ambiguousDelivery` with zero auto-replay.
                    if !retry_safe && error.may_have_been_delivered {
                        return Err(error.into_ipc_error(&req, true));
                    }
                }
            }
        }

        let fresh_gen = self.spawn_connections.current_generation();
        let mut fresh_conn = self.connect_and_handshake().await?;
        let resp = match fresh_conn.request(&req).await {
            Ok(resp) => resp,
            Err(error) => return Err(error.into_ipc_error(&req, !retry_safe)),
        };
        self.spawn_connections.put_idle(fresh_conn, fresh_gen);
        Ok(resp)
    }

    pub async fn sync_desktop_local_projects(
        &self,
        projects: Vec<crate::remote::workspace_catalog::DesktopLocalProject>,
    ) -> Result<(), IpcError> {
        match self
            .send_request(DaemonRequest::SyncDesktopLocalProjects { projects })
            .await?
        {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn list_catalog_projects(
        &self,
    ) -> Result<Vec<crate::remote::workspace_catalog::CatalogProject>, IpcError> {
        match self
            .send_request(DaemonRequest::ListCatalogProjects)
            .await?
        {
            DaemonResponse::CatalogProjectsOk { projects } => Ok(projects),
            DaemonResponse::Error {
                code: None,
                message,
                ..
            } => Err(close_workspace_sessions_capability_error(
                message,
                self.supports_close_workspace_sessions().await,
            )),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn sync_desktop_sidebar(&self, model: serde_json::Value) -> Result<u64, IpcError> {
        match self
            .send_request(DaemonRequest::SyncDesktopSidebar { model })
            .await?
        {
            DaemonResponse::SyncDesktopSidebarOk { revision } => Ok(revision),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map_or(IpcErrorCode::InternalError, IpcErrorCode::from_code_str),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn register_workspace(
        &self,
        workspace_id: &str,
        repo_root: &str,
    ) -> Result<(), IpcError> {
        // Registration precedes every spawn, so it rides the spawn pool: concurrent batch
        // spawns must not serialize on the shared general connection here.
        let resp = self
            .send_on_spawn_pool(DaemonRequest::RegisterWorkspace {
                workspace_id: workspace_id.to_string(),
                repo_root: repo_root.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            error @ DaemonResponse::Error { .. } => Err(tunnel_response_error(error)),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Ends every live PTY the daemon owns for the workspace and keeps its
    /// catalog row (idempotent). An older daemon cannot parse the request.
    pub async fn close_workspace_sessions(&self, workspace_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::CloseWorkspaceSessions {
                workspace_id: workspace_id.to_string(),
            })
            .await?;
        // Only a code-less error needs the capability to tell an older daemon from a failure.
        let advertised = !matches!(resp, DaemonResponse::Error { code: None, .. })
            || self.supports_close_workspace_sessions().await;
        close_workspace_sessions_reply(resp, advertised)
    }

    /// Revokes a workspace binding in the daemon (idempotent: an unknown
    /// workspace unregisters as success). Also terminates every live PTY the
    /// daemon owns for the workspace, so remote clients cannot keep using an
    /// already-spawned session of a project the user removed.
    pub async fn unregister_workspace(&self, workspace_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::UnregisterWorkspace {
                workspace_id: workspace_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::UnregisterWorkspaceOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn spawn_terminal(
        &self,
        client_request_id: String,
        workspace_id: String,
        options: crate::daemon::session_service::SpawnOptions,
    ) -> Result<String, IpcError> {
        Ok(self
            .spawn_terminal_with_startup(client_request_id, workspace_id, options, None, None)
            .await?
            .session_id)
    }

    /// Reads one workspace's layout document. With `after_revision` the daemon parks until the
    /// stored revision is newer (long-poll), then answers with whatever it has. `worktree_key`
    /// selects one worktree bucket; `None` is the workspace-level document.
    pub async fn layout_get(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: Option<u64>,
        pending_leaves: Vec<String>,
    ) -> Result<crate::remote::machine_protocol::SharedLayout, IpcError> {
        // One shot: a long-poll parks up to 25 s and must not hold the shared connection.
        match self
            .send_request_one_shot(DaemonRequest::LayoutGet {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                after_revision,
                pending_leaves,
                must_be_current: false,
            })
            .await?
        {
            DaemonResponse::LayoutOk { layout } => Ok(layout),
            response => Err(document_refusal(response)),
        }
    }

    /// Reads one layout document only if it is the current one: an SSH target that does not answer
    /// is an error, never the copy kept of its document. `None` when the daemon predates layouts.
    pub async fn layout_get_current(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> Result<Option<crate::remote::machine_protocol::SharedLayout>, IpcError> {
        let advertised = self
            .supports_capability(crate::daemon::protocol::LAYOUT_CURRENT_READ_CAPABILITY)
            .await?;
        let response = self
            .send_request_one_shot(DaemonRequest::LayoutGet {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                after_revision: None,
                pending_leaves: Vec::new(),
                must_be_current: true,
            })
            .await?;
        current_layout_reply(response, workspace_id, advertised)
    }

    /// Publishes a layout document. A stale base is a domain answer, not a failure: the caller
    /// receives the stored document with `conflict` set and rebases onto it.
    pub async fn layout_put(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base_revision: u64,
        tabs: Vec<crate::remote::machine_protocol::SharedTab>,
    ) -> Result<crate::remote::machine_protocol::LayoutPutOutcome, IpcError> {
        // One shot: an SSH project's write is answered only after its machine was asked.
        match self
            .send_request_one_shot(DaemonRequest::LayoutPut {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                base_revision,
                tabs,
            })
            .await?
        {
            DaemonResponse::LayoutOk { layout } => {
                Ok(crate::remote::machine_protocol::LayoutPutOutcome {
                    layout,
                    conflict: false,
                })
            }
            DaemonResponse::LayoutConflict { layout } => {
                Ok(crate::remote::machine_protocol::LayoutPutOutcome {
                    layout,
                    conflict: true,
                })
            }
            // The code tells a caller whether the edit is worth sending again.
            DaemonResponse::Error { message, code, .. } => Err(IpcError::new(
                code.map_or(IpcErrorCode::InternalError, |code| {
                    IpcErrorCode::from_code_str(&code)
                }),
                message,
            )),
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Reads one workspace's view document; with `after_revision` the daemon parks while the
    /// stored revision is that one (long-poll).
    pub async fn workspace_view_get(
        &self,
        workspace_id: &str,
        after_revision: Option<u64>,
    ) -> Result<crate::remote::machine_protocol::WorkspaceView, IpcError> {
        // One shot, as a layout long-poll: it must not hold the shared connection.
        match self
            .send_request_one_shot(DaemonRequest::WorkspaceViewGet {
                workspace_id: workspace_id.to_owned(),
                after_revision,
            })
            .await?
        {
            DaemonResponse::WorkspaceViewOk { view } => Ok(view),
            response => Err(document_refusal(response)),
        }
    }

    /// Writes worktree order and reads. A stale base is a domain answer: the caller receives the
    /// stored document with `conflict` set.
    pub async fn workspace_view_put(
        &self,
        workspace_id: &str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<crate::remote::machine_protocol::PaneMarkRead>,
    ) -> Result<crate::remote::machine_protocol::WorkspaceViewPutOutcome, IpcError> {
        // One shot, as a layout write.
        match self
            .send_request_one_shot(DaemonRequest::WorkspaceViewPut {
                workspace_id: workspace_id.to_owned(),
                base_revision,
                worktree_order,
                read,
            })
            .await?
        {
            DaemonResponse::WorkspaceViewOk { view } => {
                Ok(crate::remote::machine_protocol::WorkspaceViewPutOutcome {
                    view,
                    conflict: false,
                })
            }
            DaemonResponse::WorkspaceViewConflict { view } => {
                Ok(crate::remote::machine_protocol::WorkspaceViewPutOutcome {
                    view,
                    conflict: true,
                })
            }
            response => Err(document_refusal(response)),
        }
    }

    pub async fn spawn_terminal_with_startup(
        &self,
        client_request_id: String,
        workspace_id: String,
        options: crate::daemon::session_service::SpawnOptions,
        startup: Option<TerminalStartup>,
        session_id: Option<String>,
    ) -> Result<DaemonSpawnResult, IpcError> {
        let crate::daemon::session_service::SpawnOptions {
            worktree,
            cwd,
            cols,
            rows,
            shell,
        } = options;
        let resp = self
            .send_on_spawn_pool(DaemonRequest::Spawn {
                client_request_id,
                workspace_id,
                worktree,
                cwd,
                cols,
                rows,
                shell,
                startup,
                local_split: None,
                session_id,
            })
            .await?;

        match resp {
            DaemonResponse::SpawnOk {
                session_id,
                epoch,
                session,
            } => Ok(DaemonSpawnResult {
                session_id,
                epoch,
                session,
            }),
            DaemonResponse::AgentResumeInvalid { message } => Err(IpcError::new(
                IpcErrorCode::AgentResumeInvalid,
                "Agent resume startup validation failed",
            )
            .with_details(serde_json::json!({
                "reason": message,
            }))),
            DaemonResponse::AgentSessionConflict {
                agent_type,
                provider_key,
                provider_id,
                existing_session_id,
            } => Err(IpcError::new(
                IpcErrorCode::AgentSessionConflict,
                "Agent provider session is already owned by another terminal",
            )
            .with_details(serde_json::json!({
                "agentType": agent_type,
                "providerKey": provider_key,
                "providerId": provider_id,
                "existingSessionId": existing_session_id,
            }))),
            DaemonResponse::ProtocolMismatch {
                expected_version,
                received_version,
            } => Err(daemon_protocol_mismatch_error(
                expected_version,
                received_version,
            )),
            // Keep the daemon's structured code (e.g. SESSION_ID_CONFLICT, INVALID_ARGUMENT).
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Old daemons answer an unknown request with an uncoded Error; that is a protocol gap,
    /// never evidence of a local shell, so it must not fall back to a local save.
    pub async fn detect_manual_ssh(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::terminal::manual_ssh::ManualSshProcess>, IpcError> {
        let resp = self
            .send_request(DaemonRequest::DetectManualSsh {
                session_id: session_id.to_string(),
            })
            .await?;
        manual_ssh_response(resp)
    }

    pub async fn describe_session(
        &self,
        session_id: &str,
    ) -> Result<DaemonSessionDetails, IpcError> {
        let resp = self
            .send_request(DaemonRequest::DescribeSession {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn describe_session_identity(
        &self,
        session_id: &str,
    ) -> Result<(DaemonSessionDetails, Option<String>), IpcError> {
        match self
            .send_request(DaemonRequest::DescribeSession {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::DescribeSessionOk {
                session,
                daemon_epoch,
            } => Ok((session, daemon_epoch)),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal(
                "Unexpected identity description response",
            )),
        }
    }

    pub async fn discover_agent_session(
        &self,
        session_id: &str,
        agent_type: &str,
    ) -> Result<Option<String>, IpcError> {
        match self
            .send_request(DaemonRequest::DiscoverAgentSession {
                session_id: session_id.to_string(),
                agent_type: agent_type.to_string(),
            })
            .await?
        {
            DaemonResponse::DiscoverAgentSessionOk {
                provider_session_id,
            } => Ok(provider_session_id),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon agent-session discovery response",
            )),
        }
    }

    pub async fn reset_agent_state(&self, session_id: &str) -> Result<(), IpcError> {
        match self
            .send_request(DaemonRequest::ResetAgentState {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::ResetAgentStateOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon reset agent state response",
            )),
        }
    }

    /// Drops the session's OSC 7501 `done`/`error` outcome once the user has seen it.
    pub async fn acknowledge_agent_outcome(&self, session_id: &str) -> Result<(), IpcError> {
        self.acknowledge_agent_outcome_episode(session_id, None)
            .await
    }

    pub async fn acknowledge_agent_outcome_episode(
        &self,
        session_id: &str,
        expected_episode: Option<String>,
    ) -> Result<(), IpcError> {
        acknowledge_outcome_response(
            self.send_request(DaemonRequest::AcknowledgeAgentOutcome {
                session_id: session_id.to_string(),
                expected_episode,
            })
            .await?,
        )
    }

    /// Streams desktop-directed remote events (the gateway lives in the daemon,
    /// so this is the only path a remote-issued request has to reach the GUI).
    /// The returned receiver closes when the daemon goes away.
    pub async fn subscribe_remote_events(
        &self,
    ) -> Result<mpsc::Receiver<DaemonRemoteEvent>, IpcError> {
        self.subscribe_remote_events_with_capabilities(Vec::new())
            .await
            .map(|(rx, _)| rx)
    }

    /// Subscribes to desktop-directed remote events while announcing to a supporting daemon
    /// that this desktop app obeys `<profile dir>/ferryx-owner.lock` (`SetAppSeen(Aware)` on
    /// the same connection before `SubscribeRemoteEvents`). Falls back cleanly on older daemons
    /// that do not advertise `browserRegistryV1`.
    pub async fn subscribe_remote_events_as_lock_aware_desktop(
        &self,
    ) -> Result<mpsc::Receiver<DaemonRemoteEvent>, IpcError> {
        self.subscribe_remote_events_as_lock_aware_desktop_with_capabilities(Vec::new())
            .await
            .map(|(rx, _)| rx)
    }

    /// Combines profile-lock awareness announcement (`SetAppSeen(Aware)`) with advertising
    /// `client_capabilities` (such as [`crate::daemon::protocol::BROWSER_SYNC_CAPABILITY`]) on the
    /// same `SubscribeRemoteEvents` stream, returning both the event receiver and the daemon's
    /// negotiated capability set.
    pub async fn subscribe_remote_events_as_lock_aware_desktop_with_capabilities(
        &self,
        client_capabilities: Vec<String>,
    ) -> Result<(mpsc::Receiver<DaemonRemoteEvent>, Vec<String>), IpcError> {
        let mut conn = self.connect_and_handshake().await?;
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY)
            || conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY)
        {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if conn.has_capability(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
            let announce = DaemonRequest::BrowserRegistryApply {
                ops: vec![crate::daemon::protocol::BrowserRegistryOp::SetAppSeen {
                    state: crate::daemon::protocol::AppSeenState::Aware,
                }],
                base_revision: None,
            };
            if conn.request(&announce).await.is_err() {
                conn = self.connect_and_handshake().await?;
                if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY)
                {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
            }
        }
        Self::finish_subscribe_remote_events(conn, client_capabilities).await
    }

    /// Streams desktop-directed remote events while announcing `client_capabilities` (such as
    /// [`crate::daemon::protocol::BROWSER_SYNC_CAPABILITY`]) when the daemon supports
    /// `browserSyncV1`. Returns both the event receiver and the daemon's negotiated capability set.
    ///
    /// When talking to an older daemon that does not advertise `browserSyncV1`, `client_capabilities`
    /// is omitted from the wire so the request encodes identically to the legacy unit variant.
    pub async fn subscribe_remote_events_with_capabilities(
        &self,
        client_capabilities: Vec<String>,
    ) -> Result<(mpsc::Receiver<DaemonRemoteEvent>, Vec<String>), IpcError> {
        let mut conn = self.connect_and_handshake().await?;
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        Self::finish_subscribe_remote_events(conn, client_capabilities).await
    }

    async fn finish_subscribe_remote_events(
        conn: ActiveConnection,
        client_capabilities: Vec<String>,
    ) -> Result<(mpsc::Receiver<DaemonRemoteEvent>, Vec<String>), IpcError> {
        let daemon_capabilities = conn.capabilities.clone();
        let advertised_client_caps =
            if conn.has_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
                client_capabilities
            } else {
                Vec::new()
            };
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = conn;

        {
            let req = DaemonRequest::SubscribeRemoteEvents {
                client_capabilities: advertised_client_caps,
            };
            let mut json = serde_json::to_string(&req).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Remote event subscription serialization failed: {e}"),
                )
            })?;
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription write failed: {e}"),
                )
            })?;
            write_half.flush().await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription flush failed: {e}"),
                )
            })?;

            let mut line = String::new();
            let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription read failed: {e}"),
                )
            })?;
            if bytes_read == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Remote event subscription failed: daemon disconnected",
                ));
            }
            let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Remote event subscription parse failed: {e}"),
                )
            })?;
            match resp {
                DaemonResponse::SubscribeRemoteEventsOk => {}
                DaemonResponse::Error { message, .. } => {
                    return Err(IpcError::new(IpcErrorCode::InternalError, message));
                }
                other => {
                    return Err(IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("Unexpected daemon response for remote events: {other:?}"),
                    ));
                }
            }
        }

        let (tx, rx) = mpsc::channel(64);
        ferryx_foundation::task::spawn(async move {
            // Held open for the stream's life: the daemon reads EOF on it as "the desktop is gone".
            let _write_half = write_half;
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                if let Ok(event) = serde_json::from_str::<DaemonRemoteEvent>(line.trim()) {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
                line.clear();
            }
        });

        Ok((rx, daemon_capabilities))
    }

    /// Whether the connected daemon advertises `browserSyncV1` (owns browser sync and
    /// `BrowserLibrary`).
    pub async fn has_browser_sync(&self) -> Result<bool, IpcError> {
        self.supports_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY)
            .await
    }

    pub async fn subscribe_dag(
        &self,
        workspace_id: &str,
        project_path: &str,
    ) -> Result<mpsc::Receiver<DaemonStreamMessage<'static>>, IpcError> {
        self.subscribe_dag_bound(workspace_id, project_path, None)
            .await
    }

    /// Opens the message stream of one browser tab on a paired host: a sender for the client's
    /// text messages and a receiver for the host's. Dropping both closes the host's socket.
    pub async fn attach_paired_browser(
        &self,
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
        browser_id: String,
    ) -> Result<PairedBrowserMessages, crate::paired_host::client::ClientError> {
        use tokio::io::AsyncReadExt;
        let failed = |code: &str| crate::paired_host::client::ClientError {
            code: code.to_owned(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        };
        let unavailable = || failed("DAEMON_UNAVAILABLE");
        let ActiveConnection {
            mut reader,
            mut writer,
            ..
        } = self
            .connect_and_handshake()
            .await
            .map_err(|_| unavailable())?;
        let mut line = String::new();
        for request in [
            DaemonRequest::GetCapabilities,
            DaemonRequest::PairedBrowserAttach {
                host_id,
                generation,
                browser_id,
            },
        ] {
            let mut json = serde_json::to_vec(&request).map_err(|_| failed("INVALID_REQUEST"))?;
            json.push(b'\n');
            writer.write_all(&json).await.map_err(|_| unavailable())?;
            writer.flush().await.map_err(|_| unavailable())?;
            line.clear();
            reader
                .read_line(&mut line)
                .await
                .map_err(|_| unavailable())?;
            match serde_json::from_str(line.trim()).map_err(|_| unavailable())? {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == super::protocol::PAIRED_BROWSER_CAPABILITY)
                    {
                        return Err(failed("DAEMON_UPDATE_REQUIRED"));
                    }
                }
                DaemonResponse::PairedBrowserAttachOk => {}
                DaemonResponse::PairedHostOperationError { error } => return Err(error),
                _ => return Err(unavailable()),
            }
        }

        let (incoming_tx, incoming) = mpsc::channel(8);
        let (outgoing, mut outgoing_rx) = mpsc::channel::<String>(64);
        ferryx_foundation::task::spawn(async move {
            while let Some(text) = outgoing_rx.recv().await {
                let Ok(len) = u32::try_from(text.len()) else {
                    break;
                };
                let mut frame = Vec::with_capacity(5 + text.len());
                frame.push(0x02);
                frame.extend_from_slice(&len.to_be_bytes());
                frame.extend_from_slice(text.as_bytes());
                if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        });
        ferryx_foundation::task::spawn(async move {
            loop {
                let frame = async {
                    let mut header = [0u8; 5];
                    reader.read_exact(&mut header).await.ok()?;
                    let len =
                        u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
                    if header[0] == 0x00
                        || len > crate::paired_host::client::BROWSER_MAX_FRAME_BYTES
                    {
                        return None;
                    }
                    // The kind byte stays in front of the payload for the renderer.
                    let mut message = vec![0u8; 1 + len];
                    message[0] = header[0];
                    reader.read_exact(&mut message[1..]).await.ok()?;
                    Some(message)
                };
                let message = tokio::select! {
                    _ = incoming_tx.closed() => break,
                    message = frame => message,
                };
                let Some(message) = message else { break };
                if incoming_tx.send(message).await.is_err() {
                    break;
                }
            }
        });
        Ok(PairedBrowserMessages { outgoing, incoming })
    }

    /// Opens a raw byte stream bridged to a paired host's TCP forward target
    /// (`DaemonRequest::PairedTcpForwardAttach`). Returns `tokio::io::join(reader, writer)` so
    /// bytes already buffered by `BufReader` past `PairedTcpForwardAttachOk`'s newline are
    /// preserved across Unix sockets and Windows loopback TCP connections alike.
    pub async fn attach_paired_tcp_forward(
        &self,
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PairedTcpForwardStream, crate::paired_host::client::ClientError> {
        let failed = |code: &str| crate::paired_host::client::ClientError {
            code: code.to_owned(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        };
        let unavailable = || failed("DAEMON_UNAVAILABLE");
        let ActiveConnection {
            mut reader,
            mut writer,
            ..
        } = self
            .connect_and_handshake()
            .await
            .map_err(|_| unavailable())?;
        let request = DaemonRequest::PairedTcpForwardAttach {
            host_id,
            generation,
            remote_host,
            remote_port,
        };
        let mut json = serde_json::to_vec(&request).map_err(|_| failed("INVALID_REQUEST"))?;
        json.push(b'\n');
        writer.write_all(&json).await.map_err(|_| unavailable())?;
        writer.flush().await.map_err(|_| unavailable())?;

        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|_| unavailable())?;
        if read == 0 {
            return Err(unavailable());
        }
        match serde_json::from_str::<DaemonResponse>(line.trim()).map_err(|_| unavailable())? {
            DaemonResponse::PairedTcpForwardAttachOk => Ok(tokio::io::join(reader, writer)),
            DaemonResponse::PairedHostOperationError { error } => Err(error),
            DaemonResponse::Error { code: None, .. } => Err(failed("DAEMON_UPDATE_REQUIRED")),
            DaemonResponse::Error {
                code: Some(code), ..
            } => Err(failed(&code)),
            _ => Err(unavailable()),
        }
    }
    /// Opens a `SubscribeGrid` frame stream and the sender for its resizes. `None`: this daemon
    /// predates `gridFramesV1`, and nothing but the capability query was sent to it.
    pub async fn subscribe_grid(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Option<GridSubscription>, IpcError> {
        let ActiveConnection {
            mut reader,
            mut writer,
            ..
        } = self.connect_and_handshake().await?;
        let mut line = String::new();
        for request in [
            DaemonRequest::GetCapabilities,
            DaemonRequest::SubscribeGrid {
                session_id: session_id.to_string(),
                cols,
                rows,
            },
        ] {
            let mut json =
                serde_json::to_vec(&request).map_err(|e| IpcError::internal(e.to_string()))?;
            json.push(b'\n');
            writer
                .write_all(&json)
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            writer
                .flush()
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            line.clear();
            reader
                .read_line(&mut line)
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            let response: DaemonResponse =
                serde_json::from_str(line.trim()).map_err(|e| IpcError::internal(e.to_string()))?;
            match response {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == super::protocol::GRID_FRAMES_CAPABILITY)
                    {
                        return Ok(None);
                    }
                }
                DaemonResponse::SubscribeGridOk => {}
                other => {
                    return Err(IpcError::internal(format!(
                        "Grid subscription rejected: {other:?}"
                    )))
                }
            }
        }
        let (tx, rx) = mpsc::channel(8);
        let (control_tx, mut controls) = mpsc::channel::<(u16, u16)>(8);
        ferryx_foundation::task::spawn(async move {
            loop {
                line.clear();
                tokio::select! {
                    _ = tx.closed() => break,
                    control = controls.recv() => {
                        let Some((cols, rows)) = control else { break; };
                        let Ok(mut json) = serde_json::to_vec(&super::protocol::GridResize { cols, rows }) else { break; };
                        json.push(b'\n');
                        if writer.write_all(&json).await.is_err() || writer.flush().await.is_err() { break; }
                    }
                    read = reader.read_line(&mut line) => {
                        if !matches!(read, Ok(n) if n > 0) { break; }
                        let Ok(frame) = serde_json::from_str::<crate::remote::protocol::RemoteGridFrame>(line.trim()) else { break; };
                        if tx.send(frame).await.is_err() { break; }
                    }
                }
            }
        });
        Ok(Some((rx, control_tx)))
    }

    /// Subscribes with an optional paired binding. With a binding the daemon streams
    /// from the authenticated remote host rather than scanning `project_path` locally.
    /// Reads whether the daemon's mail store exists on disk and whether it is open, without
    /// creating `mail.db` or prompting the OS keystore. Returns `None` if an older daemon does
    /// not support `MailStatus`.
    pub async fn mail_status(
        &self,
    ) -> Result<Option<crate::daemon::mail_service::MailStatus>, IpcError> {
        match self.send_request_one_shot(DaemonRequest::MailStatus).await {
            Ok(DaemonResponse::MailStatusOk { configured, opened }) => {
                Ok(Some(crate::daemon::mail_service::MailStatus {
                    configured,
                    opened,
                }))
            }
            Ok(DaemonResponse::Error { code: None, .. }) => Ok(None),
            Ok(DaemonResponse::Error {
                message,
                code: Some(code),
                details,
            }) => {
                let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
                error.details = details;
                Err(error)
            }
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens the daemon's mail event stream. The receiver ends when the daemon closes it or
    /// the receiver is dropped. `None`: this daemon predates the mail backend.
    pub async fn subscribe_mail(
        &self,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail_proto::MailEvent>>, IpcError> {
        self.subscribe_mail_request(DaemonRequest::SubscribeMail)
            .await
    }

    /// Passively opens the daemon's mail event stream without creating `mail.db` or prompting the
    /// OS keystore when Mail has never been configured on this machine.
    pub async fn subscribe_mail_passive(
        &self,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail_proto::MailEvent>>, IpcError> {
        self.subscribe_mail_request(DaemonRequest::SubscribeMailPassive)
            .await
    }

    async fn subscribe_mail_request(
        &self,
        subscribe_req: DaemonRequest,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail_proto::MailEvent>>, IpcError> {
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;
        let exchange = |req: &DaemonRequest| {
            let mut json = serde_json::to_string(req).unwrap_or_default();
            json.push('\n');
            json
        };
        let io = |e: std::io::Error| {
            IpcError::new(IpcErrorCode::IoError, format!("mail subscription: {e}"))
        };
        let mut line = String::new();
        let is_passive = matches!(subscribe_req, DaemonRequest::SubscribeMailPassive);
        for req in [DaemonRequest::GetCapabilities, subscribe_req] {
            write_half
                .write_all(exchange(&req).as_bytes())
                .await
                .map_err(io)?;
            write_half.flush().await.map_err(io)?;
            line.clear();
            if reader.read_line(&mut line).await.map_err(io)? == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "mail subscription: daemon disconnected",
                ));
            }
            let response: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("mail subscription parse failed: {e}"),
                )
            })?;
            match response {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == crate::daemon::mail_service::MAIL_CAPABILITY)
                    {
                        return Ok(None);
                    }
                }
                DaemonResponse::SubscribeMailOk => {}
                DaemonResponse::Error { code: None, .. } if is_passive => {
                    // Older daemon that knows `mailV1` but predates `SubscribeMailPassive`.
                    return Ok(None);
                }
                DaemonResponse::Error {
                    message,
                    code,
                    details,
                } => {
                    let mut error = IpcError::new(
                        code.as_deref()
                            .map(IpcErrorCode::from_code_str)
                            .unwrap_or(IpcErrorCode::InternalError),
                        message,
                    );
                    error.details = details;
                    return Err(error);
                }
                other => {
                    return Err(IpcError::internal(format!(
                        "Unexpected daemon response for mail subscription: {other:?}"
                    )));
                }
            }
        }
        let (tx, rx) = mpsc::channel(64);
        ferryx_foundation::task::spawn(async move {
            let _write_half = write_half;
            loop {
                line.clear();
                tokio::select! {
                    biased;
                    _ = tx.closed() => break,
                    read = reader.read_line(&mut line) => {
                        if !matches!(read, Ok(n) if n > 0) {
                            break;
                        }
                        if let Ok(DaemonStreamMessage::Mail { event }) =
                            serde_json::from_str::<DaemonStreamMessage<'static>>(line.trim())
                        {
                            if tx.send(event).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        Ok(Some(rx))
    }

    pub async fn subscribe_dag_bound(
        &self,
        workspace_id: &str,
        project_path: &str,
        paired: Option<crate::daemon::protocol::PairedDagBinding>,
    ) -> Result<mpsc::Receiver<DaemonStreamMessage<'static>>, IpcError> {
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;

        {
            let req = DaemonRequest::SubscribeDag {
                workspace_id: workspace_id.to_string(),
                project_path: project_path.to_string(),
                paired,
            };
            let mut json = serde_json::to_string(&req).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("DAG subscription serialization failed: {e}"),
                )
            })?;
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription write failed: {e}"),
                )
            })?;
            write_half.flush().await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription flush failed: {e}"),
                )
            })?;

            let mut line = String::new();
            let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription read failed: {e}"),
                )
            })?;
            if bytes_read == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "DAG subscription failed: daemon disconnected",
                ));
            }
            let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("DAG subscription parse failed: {e}"),
                )
            })?;
            match resp {
                DaemonResponse::SubscribeDagOk => {}
                DaemonResponse::Error { message, .. } => {
                    return Err(IpcError::new(IpcErrorCode::InternalError, message));
                }
                other => {
                    return Err(IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("Unexpected daemon response for DAG subscription: {other:?}"),
                    ));
                }
            }
        }

        let (tx, rx) = mpsc::channel(64);
        let unsubscribe = DaemonRequest::UnsubscribeDag {
            workspace_id: workspace_id.to_string(),
            project_path: project_path.to_string(),
        };
        ferryx_foundation::task::spawn(async move {
            let mut line = String::new();
            // Consumer-driven cancellation must not wait for the next stream frame:
            // `tx.closed()` resolves as soon as the receiver is dropped, even while the
            // socket is idle.
            let cancelled = loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => break true,
                    read = reader.read_line(&mut line) => {
                        match read {
                            Ok(0) | Err(_) => break false,
                            Ok(_) => {}
                        }
                        if let Ok(msg) =
                            serde_json::from_str::<DaemonStreamMessage<'static>>(line.trim())
                        {
                            if tx.send(msg).await.is_err() {
                                break true;
                            }
                        }
                        line.clear();
                    }
                }
            };

            if cancelled {
                if let Ok(mut json) = serde_json::to_string(&unsubscribe) {
                    json.push('\n');
                    let _ = write_half.write_all(json.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            }
            // Dropping both halves closes the owned connection so the daemon side
            // observes EOF even if the unsubscribe write failed.
            drop(write_half);
            drop(reader);
        });

        Ok(rx)
    }

    pub async fn attach(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, false, false)
            .await
    }

    /// Attaches a native terminal emulator surface that takes over live VT query replies
    /// (DSR/CPR, DA, DECRQM, etc.) from the daemon's screen mirror for this session.
    pub async fn attach_native(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, false, true)
            .await
    }

    /// Attaches like [`Self::attach`]; with `control_only` the stream carries every non-output
    /// frame and no `Output`. Only meaningful against a daemon that [`Self::supports_control_stream`];
    /// an older one ignores the flag and streams output as before.
    pub async fn attach_stream(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        control_only: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, control_only, false)
            .await
    }

    async fn attach_stream_with_options(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        control_only: bool,
        handles_vt_queries: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        // The same bounded handshake every request connection uses: a silent owner is reported
        // within the handshake wait, a retiring one is retried, and a mismatched one enters the
        // update-pending path.
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;
        let mut line = String::new();

        // Binary frames are asked for unconditionally: the daemon switches only when its
        // `AttachOk` acknowledges them, so an older daemon or a legacy-peer route stays on JSON.
        // The history is asked for once, as segments; an older daemon sends it flat as well.
        let attach_req = DaemonRequest::Attach {
            session_id: session_id.to_string(),
            after_sequence,
            control_only,
            binary_output: true,
            handles_vt_queries,
            history_as_segments: true,
        };
        let mut attach_json = serde_json::to_string(&attach_req).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Attach serialization failed: {e}"),
            )
        })?;
        attach_json.push('\n');
        write_half
            .write_all(attach_json.as_bytes())
            .await
            .map_err(|e| {
                IpcError::new(IpcErrorCode::IoError, format!("Attach write failed: {e}"))
            })?;
        write_half.flush().await.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Attach flush failed: {e}"))
        })?;

        line.clear();
        let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Attach read failed: {e}"))
        })?;
        if bytes_read == 0 || line.trim().is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::IoError,
                "Attach failed: daemon disconnected unexpectedly",
            ));
        }

        let attach_resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Attach parse failed: {e}"),
            )
        })?;

        match attach_resp {
            DaemonResponse::AttachOk {
                epoch,
                session_id: resp_session_id,
                start_sequence,
                end_sequence,
                gap,
                mut history,
                pty_cols,
                pty_rows,
                mut history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                restore_segmented_history(&mut history, &mut history_segments);
                let segments = history_segments
                    .into_iter()
                    .map(|wire| crate::terminal::output_hub::HistorySegment {
                        cols: wire.cols,
                        rows: wire.rows,
                        bytes: wire.bytes.to_vec(),
                    })
                    .collect();

                let (rx, task) = spawn_attach_stream_reader(
                    reader,
                    write_half,
                    resp_session_id.clone(),
                    binary_output,
                );

                Ok(DaemonAttachment {
                    session_id: resp_session_id,
                    epoch,
                    start_sequence,
                    end_sequence,
                    gap,
                    history,
                    history_segments: segments,
                    pty_cols,
                    pty_rows,
                    remote_generation,
                    vt_query_ownership,
                    messages: rx,
                    stream_task: task,
                })
            }
            DaemonResponse::Error {
                message,
                code,
                details,
            } => Err(parse_attach_error_response(
                message, code, details, session_id,
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response for attach",
            )),
        }
    }

    pub async fn remote_session_status(
        &self,
        session_id: &str,
    ) -> Result<DaemonResponse, IpcError> {
        // One shot: a lost SSH pane's status is answered by asking its machine.
        self.send_request_one_shot(DaemonRequest::RemoteSessionDetails {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn retry_remote_session(&self, session_id: &str) -> Result<DaemonResponse, IpcError> {
        self.send_request(DaemonRequest::RetryRemoteSession {
            session_id: session_id.into(),
        })
        .await
    }

    // Never infer a remote generation after an await. Generation-less platform
    // callbacks are local-only; remote panes must supply their observed generation.
    pub async fn require_local_control(&self, session_id: &str) -> Result<(), IpcError> {
        // A session classified local stays local for the life of the daemon epoch that
        // classified it, so per-keystroke writes skip the classification round trip.
        let epoch = self.epoch();
        if epoch.is_some() && self.local_control_verified.lock().get(session_id).copied() == epoch {
            return Ok(());
        }
        match self
            .send_interactive_request(DaemonRequest::RemoteSessionDetails {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::RemoteSessionDetailsOk { details: None, .. } => {
                // Recorded against the epoch the reply came from: the handshake that carried it
                // set the client's epoch before the classification was sent.
                if let Some(epoch) = self.epoch() {
                    self.local_control_verified
                        .lock()
                        .insert(session_id.to_string(), epoch);
                }
                Ok(())
            }
            DaemonResponse::RemoteSessionDetailsOk {
                details: Some(_), ..
            } => Err(IpcError::internal(
                "Remote input requires the generation observed at input time",
            )
            .with_details(serde_json::json!({"kind":"staleGeneration", "inputWritten":false}))),
            DaemonResponse::RemoteSessionError { failure } => {
                Err(IpcError::internal(failure.to_string()).with_details(
                    serde_json::to_value(failure)
                        .map_err(|error| IpcError::internal(error.to_string()))?,
                ))
            }
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected remote session classification response",
            )),
        }
    }

    pub async fn write_terminal_at_generation(
        &self,
        session_id: &str,
        generation: Option<u64>,
        data: Vec<u8>,
    ) -> Result<(), IpcError> {
        match generation {
            Some(generation) => {
                let result = crate::ipc::terminal::remote_control_result(
                    self.send_interactive_request(DaemonRequest::RemoteWrite {
                        session_id: session_id.into(),
                        generation,
                        data,
                    })
                    .await?,
                );
                crate::ipc::terminal::report_input_held(session_id, &result);
                result
            }
            None => self.write_terminal(session_id, data).await,
        }
    }

    pub async fn resize_terminal_at_generation(
        &self,
        session_id: &str,
        generation: Option<u64>,
        cols: u16,
        rows: u16,
    ) -> Result<(), IpcError> {
        match generation {
            Some(generation) => crate::ipc::terminal::remote_control_result(
                self.send_interactive_request(DaemonRequest::RemoteResize {
                    session_id: session_id.into(),
                    generation,
                    cols,
                    rows,
                })
                .await?,
            ),
            None => self.resize_terminal(session_id, cols, rows).await,
        }
    }

    /// Sends a local write or resize, resending it while the daemon refuses it HANDOVER_BUSY
    /// (a commit is being decided and nothing was written), up to the retry budget.
    async fn send_local_control(&self, req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let deadline = tokio::time::Instant::now() + HANDOVER_BUSY_RETRY_BUDGET;
        let mut backoff = Duration::from_millis(10);
        loop {
            let response = self.send_interactive_request(req.clone()).await?;
            let now = tokio::time::Instant::now();
            if !is_handover_busy(&response) || now >= deadline {
                return Ok(response);
            }
            tokio::time::sleep_until((now + backoff).min(deadline)).await;
            backoff = (backoff * 2).min(Duration::from_millis(200));
        }
    }

    pub async fn write_terminal(&self, session_id: &str, data: Vec<u8>) -> Result<(), IpcError> {
        self.write_terminal_guarded(session_id, data, None).await
    }

    pub async fn write_terminal_guarded(
        &self,
        session_id: &str,
        data: Vec<u8>,
        expected_conversation_id: Option<String>,
    ) -> Result<(), IpcError> {
        self.require_local_control(session_id).await?;
        let resp = self
            .send_local_control(DaemonRequest::Write {
                session_id: session_id.to_string(),
                data,
                expected_conversation_id,
            })
            .await?;

        let result = match resp {
            DaemonResponse::WriteOk => Ok(()),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = local_control_error(message, code);
                if details.is_some() {
                    error.details = details;
                }
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        };
        crate::ipc::terminal::report_input_held(session_id, &result);
        result
    }

    /// Queries afresh like the other capability helpers; tunnel support is never cached.
    pub async fn supports_ssh_tunnel(&self) -> bool {
        matches!(
            self.send_request(DaemonRequest::GetCapabilities).await,
            Ok(DaemonResponse::CapabilitiesOk { capabilities })
                if capabilities.iter().any(|c| c == crate::daemon::protocol::SSH_TUNNEL_CAPABILITY)
        )
    }

    /// The answer for `capability` from the capability set of the current daemon epoch, or
    /// `None` when that set is missing, belongs to another epoch, or cannot decide it (a legacy
    /// daemon that does not advertise its full set in the handshake).
    fn cached_capability(&self, capability: &str) -> Option<bool> {
        let current = self.epoch()?;
        let cache = self.capability_cache.read();
        let (epoch, capabilities) = cache.as_ref()?;
        if *epoch != current {
            return None;
        }
        if capabilities.iter().any(|c| c == capability) {
            return Some(true);
        }
        capabilities
            .iter()
            .any(|c| c == HANDSHAKE_FULL_CAPABILITIES_V1)
            .then_some(false)
    }

    /// Never takes the shared `connection` lock: a paste probes this before its first byte, and
    /// the keys typed after it wait for the paste, so a capability check must not queue behind
    /// an unrelated request in flight on that connection. A miss handshakes on its own
    /// connection, which refreshes the cache for the daemon's epoch.
    ///
    /// An error says the daemon could not be asked, which is not an answer of "unsupported".
    pub async fn supports_capability(&self, capability: &str) -> Result<bool, IpcError> {
        if let Some(supported) = self.cached_capability(capability) {
            return Ok(supported);
        }
        let mut conn = self.connect_and_handshake().await?;
        // The handshake just recorded this epoch; no await separates the two reads.
        let epoch = self.epoch();
        if !conn.needs_capability_fallback(capability) {
            return Ok(conn.has_capability(capability));
        }

        let req = DaemonRequest::GetCapabilities;
        match conn
            .request(&req)
            .await
            .map_err(|error| error.into_ipc_error(&req, false))?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => {
                conn.merge_capabilities(capabilities);
                if let Some(epoch) = epoch {
                    *self.capability_cache.write() = Some((epoch, conn.capabilities.clone()));
                }
                Ok(conn.has_capability(capability))
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal(
                "Unexpected daemon capabilities response",
            )),
        }
    }

    /// Whether the daemon serves identified, cancellable pastes (`PasteWrite`/`CancelPaste`).
    /// An older daemon, or one that cannot answer, is treated as not supporting them.
    pub async fn supports_paste_cancel(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::PASTE_CANCEL_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon advertises `capability`. An older daemon, or one that cannot answer,
    /// is treated as not supporting it.
    pub async fn supports_capability_or_false(&self, capability: &str) -> bool {
        self.supports_capability(capability).await.unwrap_or(false)
    }

    /// Whether the daemon spawns `TerminalStartup::AgentLaunch`. An older daemon answers that
    /// startup with an untyped malformed-request error, so callers gate on this instead.
    pub async fn supports_agent_launch(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon spawns `TerminalStartup::SetupCommand`. An older daemon cannot decode
    /// that startup, so callers gate on this instead.
    pub async fn supports_setup_command(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::SETUP_COMMAND_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon spawns `TerminalStartup::Shell`. An older daemon cannot decode that
    /// startup, so callers gate on this instead.
    pub async fn supports_shell_env(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::SHELL_ENV_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon honours `Attach { controlOnly: true }`.
    pub async fn supports_control_stream(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::CONTROL_STREAM_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon serves `CloseWorkspaceSessions`. An older daemon cannot end a removed
    /// project's sessions, so the remove dialog says they keep running.
    /// Whether the daemon keeps per-workspace view documents. An error means "not known yet",
    /// so a caller does not remember it as unsupported.
    pub async fn supports_workspace_view(&self) -> Result<bool, IpcError> {
        self.supports_capability(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY)
            .await
    }

    pub async fn supports_close_workspace_sessions(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    pub async fn supports_terminal_continue(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Opens a cancellable paste on a local session and returns its id for `PasteWrite` chunks.
    /// Same local-control gate as `write_terminal`.
    pub async fn begin_paste(&self, session_id: &str) -> Result<String, IpcError> {
        self.require_local_control(session_id).await?;
        match self
            .send_local_control(DaemonRequest::BeginPaste {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::BeginPasteOk { paste_id } => Ok(paste_id),
            response => Err(write_response(response)
                .err()
                .unwrap_or_else(|| IpcError::internal("Unexpected paste registration reply"))),
        }
    }

    pub async fn write_paste_chunk(
        &self,
        session_id: &str,
        paste_id: &str,
        data: Vec<u8>,
        final_chunk: bool,
    ) -> Result<(), IpcError> {
        self.require_local_control(session_id).await?;
        let resp = self
            .send_local_control(DaemonRequest::PasteWrite {
                session_id: session_id.to_string(),
                paste_id: paste_id.to_string(),
                data,
                final_chunk,
            })
            .await?;
        let result = write_response(resp);
        crate::ipc::terminal::report_input_held(session_id, &result);
        result
    }

    /// Cancels the paste `paste_id` server-side: (found, bytes_written, settled).
    pub async fn cancel_paste(
        &self,
        session_id: &str,
        paste_id: &str,
    ) -> Result<(bool, u64, bool), IpcError> {
        match self
            .send_interactive_request(DaemonRequest::CancelPaste {
                session_id: session_id.to_string(),
                paste_id: paste_id.to_string(),
            })
            .await?
        {
            DaemonResponse::CancelPasteOk {
                found,
                bytes_written,
                settled,
            } => Ok((found, bytes_written, settled)),
            other => Err(write_response(other).err().unwrap_or_else(|| {
                IpcError::new(IpcErrorCode::InternalError, "Unexpected daemon response")
            })),
        }
    }

    pub async fn resize_terminal(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), IpcError> {
        // The native surface dispatcher is generation-less. Geometry is not payload
        // input: resolving the remote's CURRENT generation here is safe (the daemon
        // applies it under its live connection), unlike generation-less writes which
        // must be rejected for remote sessions.
        match self
            .send_interactive_request(DaemonRequest::RemoteSessionDetails {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::RemoteSessionDetailsOk {
                details: Some(details),
                ..
            } => {
                return crate::ipc::terminal::remote_control_result(
                    self.send_interactive_request(DaemonRequest::RemoteResize {
                        session_id: session_id.into(),
                        generation: details.generation,
                        cols,
                        rows,
                    })
                    .await?,
                );
            }
            DaemonResponse::RemoteSessionError { failure } => {
                return Err(IpcError::internal(failure.to_string()).with_details(
                    serde_json::to_value(failure)
                        .map_err(|error| IpcError::internal(error.to_string()))?,
                ));
            }
            DaemonResponse::Error { message, .. } => return Err(IpcError::internal(message)),
            _ => {}
        }
        let resp = self
            .send_local_control(DaemonRequest::Resize {
                session_id: session_id.to_string(),
                cols,
                rows,
            })
            .await?;

        match resp {
            DaemonResponse::ResizeOk => Ok(()),
            DaemonResponse::Error { message, code, .. } => Err(local_control_error(message, code)),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn signal_terminal(
        &self,
        session_id: &str,
        signal: TerminalSignal,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Signal {
                session_id: session_id.to_string(),
                signal,
            })
            .await?;

        match resp {
            DaemonResponse::SignalOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Input fencing (todo 12): who types into `session_id` now. `None` when
    /// the right is free. The holder is the daemon's `InputHolder` JSON.
    pub async fn input_ownership_status(
        &self,
        session_id: &str,
    ) -> Result<Option<serde_json::Value>, IpcError> {
        match self
            .send_request(DaemonRequest::InputOwnershipStatus {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::InputOwnershipOk { holder, .. } => Ok(holder),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Input fencing (todo 12): take the input right for `session_id` from its
    /// current holder (the indicator's takeover action).
    pub async fn input_ownership_takeover(
        &self,
        session_id: &str,
    ) -> Result<Option<serde_json::Value>, IpcError> {
        match self
            .send_request(DaemonRequest::InputOwnershipTakeover {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::InputOwnershipOk { holder, .. } => Ok(holder),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Ends a session and leaves every layout alone: restarts and cleanup.
    pub async fn close_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        self.close_terminal_with(session_id, crate::terminal::ClosePurpose::Pane, false)
            .await
    }

    /// [`Self::close_terminal`] for `purpose`: a stop of the pane's work also ends its process tree.
    pub async fn close_terminal_for(
        &self,
        session_id: &str,
        purpose: crate::terminal::ClosePurpose,
    ) -> Result<(), IpcError> {
        self.close_terminal_with(session_id, purpose, false).await
    }

    /// A user close: the session ends and its panes leave every layout that shows it.
    pub async fn close_terminal_everywhere(&self, session_id: &str) -> Result<(), IpcError> {
        self.close_terminal_with(session_id, crate::terminal::ClosePurpose::Pane, true)
            .await
    }

    async fn close_terminal_with(
        &self,
        session_id: &str,
        purpose: crate::terminal::ClosePurpose,
        remove_panes: bool,
    ) -> Result<(), IpcError> {
        // The daemon carries out a user close of a paired session: it keeps the intent while the
        // owner is unreachable.
        let deferred = remove_panes
            && session_id.starts_with("daemon-session:")
            && matches!(
                self.send_request(DaemonRequest::GetCapabilities).await,
                Ok(DaemonResponse::CapabilitiesOk { capabilities })
                    if capabilities.iter().any(|name| {
                        name == crate::daemon::protocol::PAIRED_CLOSE_INTENT_CAPABILITY
                    })
            );
        if !deferred && session_id.starts_with("daemon-session:") {
            // P12 (round 2): a failed descriptor lookup must not silently skip
            // the remote close — local close is then not proof that the remote
            // PTY terminated, so surface uncertainty instead of masking it.
            match self
                .paired_terminal_descriptor(session_id.to_string())
                .await
            {
                Ok(Some(descriptor)) => {
                    let cleanup_req_id = uuid::Uuid::new_v4().to_string();
                    let close_op = crate::paired_host::client::OperationRequest {
                        host_id: descriptor.host_id.clone(),
                        generation: descriptor.generation,
                        operation: crate::paired_host::client::Operation::CloseSession {
                            session_id: descriptor.target.session_id.clone(),
                            request: crate::remote::machine_protocol::CloseSessionRequest {
                                request_id: cleanup_req_id.clone(),
                                daemon_epoch: descriptor.target.daemon_epoch,
                                remove_panes: false,
                            },
                        },
                    };
                    match self.paired_host_operation(close_op).await {
                        Ok(_) => {}
                        Err(ref e) if e.code == "SESSION_NOT_FOUND" => {}
                        Err(ref e)
                            if e.ambiguous
                                || matches!(
                                    e.code.as_str(),
                                    "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN"
                                ) =>
                        {
                            // P12: an ambiguous close is not a success. Poll the operation
                            // journal a bounded number of times for a definitive outcome;
                            // if it stays unknown, refuse to acknowledge local-only success.
                            let mut determined = false;
                            for _attempt in 0..5 {
                                let journal_req = crate::paired_host::client::OperationRequest {
                                    host_id: descriptor.host_id.clone(),
                                    generation: descriptor.generation,
                                    operation: crate::paired_host::client::Operation::Operation {
                                        request_id: cleanup_req_id.clone(),
                                    },
                                };
                                match self.paired_host_operation(journal_req).await {
                                Ok(op_resp) => if let crate::paired_host::client::OperationResult::Operation(
                                        crate::remote::machine_protocol::Operation::Completed { outcome, .. },
                                    ) = op_resp.result { match *outcome {
                                        crate::remote::machine_protocol::OperationOutcome::Error { error } => {
                                            return Err(IpcError::new(
                                                IpcErrorCode::Custom("REMOTE_CLOSE_FAILED".to_string()),
                                                format!("Remote session close failed: {}", error.message),
                                            ));
                                        }
                                        _ => {
                                            determined = true;
                                            break;
                                        }
                                    }
                                },
                                Err(journal_err) if journal_err.code == "SESSION_NOT_FOUND" => {
                                    // The paired host does not know the host/session at all:
                                    // the remote session is gone.
                                    determined = true;
                                    break;
                                }
                                // P12 (round 2): OPERATION_NOT_FOUND means the close
                                // request never committed remotely — i.e. the remote
                                // session may still be running. It is NOT proof of a
                                // closed session, so stay unresolved.
                                Err(_) => {}
                            }
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            if !determined {
                                return Err(IpcError::new(
                                IpcErrorCode::Custom("REMOTE_CLOSE_UNCERTAIN".to_string()),
                                "Remote paired-session close outcome is unknown; the session may still be running on the paired host",
                            )
                            .with_details(serde_json::json!({
                                "cleanupRequestId": cleanup_req_id,
                                "hostId": descriptor.host_id,
                                "generation": descriptor.generation,
                                "remoteSessionId": descriptor.target.session_id,
                                "remoteCloseUnknown": true,
                            })));
                            }
                        }
                        Err(e) => {
                            // P12: a definitive remote failure must not be masked by the
                            // local daemon close succeeding afterwards.
                            return Err(IpcError::new(
                                IpcErrorCode::Custom("REMOTE_CLOSE_FAILED".to_string()),
                                format!("Remote paired-session close failed: {}", e.code),
                            )
                            .with_details(serde_json::json!({
                                "hostId": descriptor.host_id,
                                "generation": descriptor.generation,
                                "remoteSessionId": descriptor.target.session_id,
                                "cause": e.code,
                            })));
                        }
                    }
                }
                Ok(None) => {}
                Err(descriptor_err) => {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom("REMOTE_CLOSE_UNCERTAIN".to_string()),
                        format!(
                            "Paired descriptor lookup failed while closing; the remote session may still be running: {}",
                            descriptor_err.code
                        ),
                    )
                    .with_details(serde_json::json!({
                        "sessionId": session_id,
                        "cause": descriptor_err.code,
                        "remoteCloseUnknown": true,
                    })));
                }
            }
        }

        self.remove_remote_connection_for_session(session_id);
        self.remove_local_connection_for_session(session_id);

        let resp = self
            .send_request(DaemonRequest::Close {
                session_id: session_id.to_string(),
                purpose,
                remove_panes,
            })
            .await?;

        match resp {
            DaemonResponse::CloseOk => Ok(()),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                if code.as_deref() == Some("SESSION_NOT_FOUND") {
                    let det = details.unwrap_or_else(|| {
                        serde_json::json!({
                            "source": "daemon_close",
                            "kind": "session_not_found",
                            "sessionId": session_id,
                        })
                    });
                    Err(IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(det))
                } else if let Some(ref c) = code {
                    let ipc_code = IpcErrorCode::from_code_str(c);
                    let mut err = IpcError::new(ipc_code, message);
                    if let Some(d) = details {
                        err = err.with_details(d);
                    }
                    Err(err)
                } else {
                    Err(IpcError::new(IpcErrorCode::InternalError, message))
                }
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn detach_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        self.remove_remote_connection_for_session(session_id);
        self.remove_local_connection_for_session(session_id);
        if !session_id.starts_with("daemon-session:") {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Detach is supported only for paired sessions",
            ));
        }
        self.paired_terminal_detach(session_id.to_string())
            .await
            .map_err(|e| IpcError::new(IpcErrorCode::InternalError, e.code))
    }

    pub async fn hibernate_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Hibernate {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::HibernateOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn suspend_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Suspend {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::SuspendOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Reopens a failed or interrupted pane that has no process.
    pub async fn retry_pane_restore(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RetryPaneRestore {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::RetryPaneRestoreOk => Ok(()),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                // What still runs the pane's agent, when that is why the retry was refused.
                let mut merged = match details {
                    Some(serde_json::Value::Object(details)) => details,
                    _ => serde_json::Map::new(),
                };
                merged.insert("code".into(), serde_json::json!(code));
                Err(IpcError::new(IpcErrorCode::InternalError, message).with_details(merged.into()))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn resume_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Resume {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::ResumeOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Live identity of every session (read-only; never collapses an error to an empty list).
    pub async fn describe_live_sessions(
        &self,
    ) -> Result<Vec<crate::daemon::protocol::LiveSessionInfo>, IpcError> {
        match self
            .send_request(DaemonRequest::DescribeLiveSessions)
            .await?
        {
            DaemonResponse::DescribeLiveSessionsOk { sessions, .. } => Ok(sessions),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn list_session_summaries(&self) -> Result<Option<SessionSummaries>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(LIST_SESSION_SUMMARIES_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::ListSessionSummaries;
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(LIST_SESSION_SUMMARIES_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::ListSessionSummariesOk {
                epoch,
                completeness,
                sessions,
            } => {
                *self.epoch.write() = Some(epoch);
                Ok(Some(SessionSummaries {
                    completeness,
                    sessions,
                }))
            }
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon session summaries response",
            )),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<String>, IpcError> {
        let resp = self.send_request(DaemonRequest::ListSessions).await?;

        match resp {
            DaemonResponse::ListSessionsOk { epoch, sessions } => {
                *self.epoch.write() = Some(epoch);
                Ok(sessions)
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// This daemon's direct-path telemetry. An older daemon answers an untyped error, reported
    /// as `DaemonUpgradeRequired` so callers can tell it from a failure.
    pub async fn direct_path_status(
        &self,
    ) -> Result<crate::paired_host::direct_metrics::DirectPathStatusResponse, IpcError> {
        match self.send_request(DaemonRequest::DirectPathStatus).await? {
            DaemonResponse::DirectPathStatusOk { status } => Ok(status),
            DaemonResponse::Error {
                code: None,
                message,
                ..
            } => Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn resource_usage(
        &self,
    ) -> Result<crate::daemon::resource_usage::HostResourceSnapshot, IpcError> {
        match self.send_request(DaemonRequest::ResourceUsage).await? {
            DaemonResponse::ResourceUsageOk { snapshot } => Ok(snapshot),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn permissions_status(
        &self,
    ) -> Result<Option<crate::daemon::protocol::DaemonPermissionsSnapshot>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::PermissionsStatus;
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::PermissionsStatusOk { snapshot } => Ok(Some(snapshot)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn request_permission(&self, target: &str) -> Result<Option<bool>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::RequestPermission {
            target: target.to_string(),
        };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::RequestPermissionOk { granted } => Ok(Some(granted)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn resource_processes(
        &self,
        session_id: Option<String>,
    ) -> Result<crate::daemon::resource_usage::ProcessListSnapshot, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support process inspection; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::ResourceProcesses { session_id };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support process inspection; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::ResourceProcessesOk { snapshot } => Ok(snapshot),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn kill_process(&self, pid: u32, started_at: Option<u64>) -> Result<(), IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support process termination; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::KillProcess { pid, started_at };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && !error.may_have_been_delivered => {
                // Connection broke before writing the request (e.g. idle socket closed after
                // daemon restart); safe to reconnect and send once.
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support process termination; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, true))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, true)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::KillProcessOk => Ok(()),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Reads the daemon-owned browser registry snapshot (`browserRegistryV1`).
    pub async fn browser_registry_get(
        &self,
        since: Option<u64>,
    ) -> Result<crate::daemon::protocol::BrowserRegistrySnapshot, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if !conn.has_capability(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserRegistryV1; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::BrowserRegistryGet { since };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if conn
                    .needs_capability_fallback(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY)
                {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
                if !conn.has_capability(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support browserRegistryV1; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::BrowserRegistryGetOk { snapshot } => Ok(snapshot),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Applies intent ops atomically to the daemon-owned browser registry (`browserRegistryV1`).
    /// Never retried once bytes may have been delivered to the daemon.
    pub async fn browser_registry_apply(
        &self,
        ops: Vec<crate::daemon::protocol::BrowserRegistryOp>,
        base_revision: Option<u64>,
    ) -> Result<crate::daemon::protocol::BrowserRegistryApplyResult, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if !conn.has_capability(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserRegistryV1; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::BrowserRegistryApply { ops, base_revision };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && !error.may_have_been_delivered => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if conn
                    .needs_capability_fallback(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY)
                {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
                if !conn.has_capability(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support browserRegistryV1; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, true))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, true)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::BrowserRegistryApplyOk { result } => Ok(result),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Requests handover of a Chromium browser profile currently owned by the daemon
    /// (`browserProfileHandoverV1`). Never retried once bytes may have been delivered.
    pub async fn browser_profile_handover(
        &self,
        profile_id: &str,
    ) -> Result<crate::daemon::protocol::ProfileHandoverResult, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if conn
            .needs_capability_fallback(crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY)
        {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if !conn.has_capability(crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserProfileHandoverV1; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::BrowserProfileHandover {
            profile_id: profile_id.to_string(),
        };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && !error.may_have_been_delivered => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if conn.needs_capability_fallback(
                    crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY,
                ) {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
                if !conn
                    .has_capability(crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY)
                {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support browserProfileHandoverV1; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, true))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, true)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::BrowserProfileHandoverOk { result } => Ok(result),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Executes a daemon-owned browser sync operation (`browserSyncV1`).
    /// Returns [`IpcErrorCode::DaemonUpgradeRequired`] when talking to an older daemon.
    pub async fn browser_sync_call(
        &self,
        op: crate::daemon::protocol::BrowserSyncOp,
    ) -> Result<serde_json::Value, IpcError> {
        let retry_safe = op.is_retry_safe();
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if !conn.has_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserSyncV1; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::BrowserSyncCall { op };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && (retry_safe || !error.may_have_been_delivered) => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY)
                {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
                if !conn.has_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support browserSyncV1; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, !retry_safe))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, !retry_safe)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::BrowserSyncCallOk { value } => Ok(value),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Executes a daemon-owned `BrowserLibrary` operation (`browserSyncV1`).
    /// Returns [`IpcErrorCode::DaemonUpgradeRequired`] when talking to an older daemon.
    pub async fn browser_library_call(
        &self,
        op: crate::daemon::protocol::BrowserLibraryOp,
    ) -> Result<serde_json::Value, IpcError> {
        let retry_safe = op.is_retry_safe();
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
            if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                conn.request(&DaemonRequest::GetCapabilities).await
            {
                conn.merge_capabilities(capabilities);
            }
        }
        if !conn.has_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserSyncV1; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::BrowserLibraryCall { op };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && (retry_safe || !error.may_have_been_delivered) => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if conn.needs_capability_fallback(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY)
                {
                    if let Ok(DaemonResponse::CapabilitiesOk { capabilities }) =
                        conn.request(&DaemonRequest::GetCapabilities).await
                    {
                        conn.merge_capabilities(capabilities);
                    }
                }
                if !conn.has_capability(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support browserSyncV1; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, !retry_safe))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, !retry_safe)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::BrowserLibraryCallOk { value } => Ok(value),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// The prompt an agent pane is asking now, or `None` when its screen holds none.
    pub async fn agent_prompt_get(
        &self,
        session_id: String,
        registry_id: Option<String>,
    ) -> Result<Option<crate::daemon::protocol::AgentPromptView>, IpcError> {
        match self
            .send_request(DaemonRequest::AgentPromptGet {
                session_id,
                registry_id,
            })
            .await?
        {
            DaemonResponse::AgentPromptGetOk { prompt } => Ok(prompt),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Answer the prompt `agent_prompt_get` returned. Never retried: an answer may have typed keys.
    pub async fn agent_prompt_answer(
        &self,
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: crate::daemon::protocol::AgentPromptAnswerInput,
        registry_id: Option<String>,
    ) -> Result<crate::scoped_contracts::DeliveryReceipt, IpcError> {
        let request = DaemonRequest::AgentPromptAnswer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            registry_id,
        };
        match self.send_request(request).await? {
            DaemonResponse::AgentPromptAnswerOk { receipt } => Ok(receipt),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Resolves an ambiguous prompt, but only against a daemon that advertises
    /// `agentPromptResolveAmbiguousV1`. A predecessor already advertises `agentPromptV1`, so
    /// that older name does not imply this request decodes: the capability is negotiated on
    /// the connection that would write it, and a peer without it receives no frame at all.
    ///
    /// A missing capability is refused as [`IpcErrorCode::UnsupportedCapability`], so the
    /// caller learns the peer is older instead of getting a decode error from it. Nothing is
    /// retried on another peer: the daemon that refused the name is the daemon this client
    /// talks to, and a retry elsewhere could type into a different machine's pane.
    pub async fn agent_prompt_resolve_ambiguous(
        &self,
        session_id: String,
        prompt_id: String,
        screen_revision: String,
    ) -> Result<(), IpcError> {
        let Some(response) = self
            .negotiated_optional_request(
                crate::daemon::protocol::AGENT_PROMPT_RESOLVE_AMBIGUOUS_CAPABILITY,
                DaemonRequest::AgentPromptResolveAmbiguous {
                    session_id,
                    prompt_id,
                    screen_revision,
                },
            )
            .await?
        else {
            return Err(IpcError::unsupported_capability(
                "The running Ferryx daemon predates resolving an ambiguous agent prompt; it works after the daemon restarts",
            ));
        };
        match response {
            DaemonResponse::AgentPromptResolveAmbiguousOk => Ok(()),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Sends a pane-chat forward (`ReferenceChatFile`) exactly as [`Self::send_request_one_shot`]
    /// does, but only to a daemon that advertises `paneChatForwardV1`.
    ///
    /// A daemon older than this GUI cannot decode the request and would answer with a raw
    /// `Malformed request: unknown variant`. It receives no frame; the caller gets
    /// [`local_daemon_too_old_for_chat`] instead. The daemon is never restarted for this: it
    /// owns every PTY, and it serves the forward once it is updated in its own time.
    pub async fn send_pane_chat_forward(
        &self,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        let capability = crate::daemon::protocol::PANE_CHAT_FORWARD_CAPABILITY;
        if !self.supports_capability(capability).await? {
            return Err(local_daemon_too_old_for_chat());
        }
        self.send_request_one_shot(request).await
    }

    pub async fn ping(&self) -> Result<(), IpcError> {
        let resp = self.send_request(DaemonRequest::Ping).await?;
        match resp {
            DaemonResponse::Pong => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_get_status(&self) -> Result<DaemonRemoteStatus, IpcError> {
        let resp = self.send_request(DaemonRequest::RemoteGetStatus).await?;
        match resp {
            DaemonResponse::RemoteStatusOk { status } => Ok(status),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_configure(&self, config: RemoteGatewayConfig) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteConfigure { config })
            .await?;
        match resp {
            DaemonResponse::RemoteConfigureOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_list_devices(&self) -> Result<Vec<DeviceInfo>, IpcError> {
        let resp = self.send_request(DaemonRequest::RemoteListDevices).await?;
        match resp {
            DaemonResponse::RemoteListDevicesOk { devices } => Ok(devices),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_list_grants(&self) -> Result<Vec<RemoteGrantInfo>, IpcError> {
        match self.send_request(DaemonRequest::RemoteListGrants).await? {
            DaemonResponse::RemoteListGrantsOk { grants } => Ok(grants),
            other => Err(grant_request_error(other)),
        }
    }

    pub async fn remote_approve_grant(
        &self,
        device_id: &str,
        workspaces: Vec<String>,
        sessions: Vec<String>,
    ) -> Result<(), IpcError> {
        let request = DaemonRequest::RemoteApproveGrant {
            device_id: device_id.to_string(),
            workspaces,
            sessions,
        };
        match self.send_request(request).await? {
            DaemonResponse::RemoteApproveGrantOk => Ok(()),
            other => Err(grant_request_error(other)),
        }
    }

    pub async fn remote_revoke_grant(&self, device_id: &str) -> Result<(), IpcError> {
        let request = DaemonRequest::RemoteRevokeGrant {
            device_id: device_id.to_string(),
        };
        match self.send_request(request).await? {
            DaemonResponse::RemoteRevokeGrantOk => Ok(()),
            other => Err(grant_request_error(other)),
        }
    }

    /// Owner role change. Never retried: the daemon's answer is the only record of the outcome.
    pub async fn remote_set_device_permission(
        &self,
        device_id: &str,
        permission: DevicePermission,
    ) -> Result<DeviceInfo, IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetDevicePermission {
                device_id: device_id.to_string(),
                permission,
            })
            .await?;
        match resp {
            DaemonResponse::RemoteSetDevicePermissionOk { device } => Ok(device),
            DaemonResponse::Error { message, code: Some(code), .. } => {
                Err(IpcError::new(IpcErrorCode::from_code_str(&code), message))
            }
            DaemonResponse::Error { .. } => Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "The running Ferryx daemon predates device role changes; they work after the daemon restarts",
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_revoke_device(&self, device_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteRevokeDevice {
                device_id: device_id.to_string(),
            })
            .await?;
        match resp {
            DaemonResponse::RemoteRevokeDeviceOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_set_active_selection(
        &self,
        selection: Option<RemoteActiveDesktopSelection>,
    ) -> Result<(), IpcError> {
        self.remote_set_active_selection_with_ssh_store(selection, None)
            .await
    }

    pub async fn remote_set_active_selection_with_ssh_store(
        &self,
        selection: Option<RemoteActiveDesktopSelection>,
        ssh_store_path: Option<PathBuf>,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetActiveSelection {
                selection,
                ssh_store_path,
            })
            .await?;
        match resp {
            DaemonResponse::RemoteSetActiveSelectionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Tells the daemon whether a desktop viewer is currently displaying `session_id` so
    /// hidden remote SSH sessions can be throttled to background priority/coalescing.
    pub async fn set_session_visibility(
        &self,
        session_id: &str,
        visible: bool,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SetSessionVisibility {
                session_id: session_id.to_owned(),
                visible,
            })
            .await?;
        match resp {
            DaemonResponse::SetSessionVisibilityOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn session_mute(&self, session_ref: &str, muted: bool) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SessionMute {
                session_ref: session_ref.to_string(),
                muted,
            })
            .await?;
        match resp {
            DaemonResponse::SessionMuteOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_set_window_focused(&self, focused: bool) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetWindowFocused { focused })
            .await?;
        match resp {
            DaemonResponse::RemoteSetWindowFocusedOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Syncs full per-window desktop presence to the daemon, falling back cleanly to
    /// `RemoteSetWindowFocused` when speaking to an older daemon that predates
    /// `UpdateDesktopPresence`.
    pub async fn update_desktop_presence(
        &self,
        presence: DesktopPresenceUpdate,
    ) -> Result<(), IpcError> {
        self.update_desktop_presence_native(presence)
            .await
            .map(|_| ())
    }

    /// Like [`Self::update_desktop_presence`], returning `Ok(true)` when the daemon accepted
    /// `UpdateDesktopPresence` natively and `Ok(false)` when it fell back to legacy
    /// `RemoteSetWindowFocused`.
    pub async fn update_desktop_presence_native(
        &self,
        presence: DesktopPresenceUpdate,
    ) -> Result<bool, IpcError> {
        let fallback_focused = presence.any_focused && presence.active_recently;
        let resp = self
            .send_request(DaemonRequest::UpdateDesktopPresence { presence })
            .await?;
        match resp {
            DaemonResponse::UpdateDesktopPresenceOk => Ok(true),
            DaemonResponse::Error { code: None, .. } => {
                self.remote_set_window_focused(fallback_focused).await?;
                Ok(false)
            }
            DaemonResponse::Error {
                code: Some(ref code),
                ..
            } if matches!(code.as_str(), "UNKNOWN_REQUEST" | "UNSUPPORTED") => {
                self.remote_set_window_focused(fallback_focused).await?;
                Ok(false)
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_get_active_selection(
        &self,
    ) -> Result<Option<RemoteActiveDesktopSelection>, IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteGetActiveSelection)
            .await?;
        match resp {
            DaemonResponse::RemoteGetActiveSelectionOk { selection } => Ok(selection),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn save_session(&self, session: PersistedWorkspaceSession) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SaveSession { session })
            .await?;

        match resp {
            DaemonResponse::SaveSessionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn load_session(&self) -> Result<Option<PersistedWorkspaceSession>, IpcError> {
        let resp = self.send_request(DaemonRequest::LoadSession).await?;

        match resp {
            DaemonResponse::LoadSessionOk { session } => Ok(session),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn clear_session(&self) -> Result<(), IpcError> {
        let resp = self.send_request(DaemonRequest::ClearSession).await?;

        match resp {
            DaemonResponse::ClearSessionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }
}

#[cfg(test)]
mod close_workspace_sessions_tests {
    use super::*;

    fn code_less(message: &str) -> DaemonResponse {
        DaemonResponse::Error {
            message: message.into(),
            code: None,
            details: None,
        }
    }

    #[test]
    fn an_older_daemon_reports_upgrade_required_and_a_failure_stays_internal() {
        assert!(
            close_workspace_sessions_reply(DaemonResponse::CloseWorkspaceSessionsOk, true).is_ok()
        );
        let older = close_workspace_sessions_reply(
            code_less("Malformed request: unknown variant `closeWorkspaceSessions`"),
            false,
        )
        .unwrap_err();
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
        let failed = close_workspace_sessions_reply(
            DaemonResponse::Error {
                message: "failed to close session".into(),
                code: Some(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_FAILED.into()),
                details: None,
            },
            true,
        )
        .unwrap_err();
        assert_eq!(failed.code, IpcErrorCode::InternalError);

        let advertised_codeless =
            close_workspace_sessions_reply(code_less("daemon is shutting down"), true).unwrap_err();
        assert_eq!(advertised_codeless.code, IpcErrorCode::InternalError);
        assert_eq!(advertised_codeless.message, "daemon is shutting down");
    }

    #[test]
    fn a_catalog_error_is_upgrade_required_only_without_the_capability() {
        let older = close_workspace_sessions_capability_error("Malformed request".into(), false);
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
        let failed = close_workspace_sessions_capability_error("catalog unreadable".into(), true);
        assert_eq!(failed.code, IpcErrorCode::InternalError);
    }
}

#[cfg(test)]
mod current_layout_tests {
    use super::*;
    use crate::remote::machine_protocol::SharedLayout;

    fn refusal(code: Option<&str>) -> DaemonResponse {
        DaemonResponse::Error {
            message: "refused".into(),
            code: code.map(str::to_owned),
            details: None,
        }
    }

    fn document() -> DaemonResponse {
        DaemonResponse::LayoutOk {
            layout: SharedLayout::empty_for("ws", None),
        }
    }

    #[test]
    fn only_a_daemon_without_layouts_answers_that_there_is_none() {
        let older = current_layout_reply(refusal(None), "ws", false).unwrap();
        assert!(older.is_none());
        let failed = current_layout_reply(refusal(None), "ws", true).unwrap_err();
        assert_eq!(failed.code, IpcErrorCode::InternalError);
        for advertised in [false, true] {
            current_layout_reply(
                refusal(Some("MACHINE_SERVICE_UNAVAILABLE")),
                "ssh:host",
                advertised,
            )
            .unwrap_err();
        }
    }

    #[test]
    fn an_older_daemon_cannot_vouch_for_the_layout_of_an_ssh_project() {
        assert!(current_layout_reply(document(), "ws", false)
            .unwrap()
            .is_some());
        assert!(current_layout_reply(document(), "ssh:host", true)
            .unwrap()
            .is_some());
        let unknown = current_layout_reply(document(), "ssh:host", false).unwrap_err();
        assert_eq!(unknown.code, IpcErrorCode::DaemonUpgradeRequired);
    }
}

#[cfg(test)]
mod forwarded_timeout_tests {
    use super::*;

    #[test]
    fn a_forwarded_request_waits_as_long_as_the_request_it_wraps() {
        let run: DaemonRequest = serde_json::from_value(serde_json::json!({
            "type": "supervisorSetup",
            "request": {"action": "run", "importMemory": false, "projects": []},
        }))
        .unwrap();
        let forwarded = DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Forward {
                supervisor_id: "work".into(),
                request: Box::new(run),
            },
        };
        assert_eq!(request_timeout(&forwarded), SUPERVISOR_GOAL_REQUEST_TIMEOUT);
    }

    #[test]
    fn a_local_wait_outlasts_its_own_timeout_and_runs_on_its_own_connection() {
        let wait = |timeout_ms: u64, host_id: Option<&str>| DaemonRequest::AgentControl {
            request: ferryx_agent_control_proto::AgentControlOp::Wait {
                session_id: "pane-1".into(),
                until: "idle".into(),
                instance: None,
                after_revision: None,
                after: 0,
                timeout_ms,
            },
            host_id: host_id.map(str::to_owned),
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        let three_minutes = wait(180_000, None);
        assert_eq!(
            request_timeout(&three_minutes),
            std::time::Duration::from_millis(180_000 + WAIT_REQUEST_SLACK_MS)
        );
        assert!(parks_until_its_timeout(&three_minutes));
        assert_eq!(
            request_timeout(&wait(u64::MAX, None)),
            std::time::Duration::from_millis(
                ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS
                    + WAIT_REQUEST_SLACK_MS
            )
        );
        assert_eq!(request_timeout(&wait(0, None)), DEFAULT_REQUEST_TIMEOUT);
        assert!(!parks_until_its_timeout(&wait(1_000, Some("mac-2"))));
    }

    /// sps-iv4: a queued send to an idle local pane answered after 20.2 s, and the flat 15 s made
    /// the hub call it outcome-unknown. The client waits longer than both of the daemon's ready
    /// waits plus the turn start.
    #[test]
    fn a_local_scheduled_send_outlasts_the_daemons_dispatch() {
        let send = DaemonRequest::AgentControl {
            request: ferryx_agent_control_proto::AgentControlOp::ScheduledSend(
                ferryx_agent_control_proto::ScheduledSendPayload {
                    request_id: "r1".to_owned(),
                    session_id: "s1".to_owned(),
                    text: "hello".to_owned(),
                    mode: ferryx_agent_control_proto::SendMode::AfterTurn,
                    expected_conversation_id: None,
                },
            ),
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        assert!(
            request_timeout(&send)
                > ferryx_agent_control_proto::delivery::PANE_READY_WAIT * 2
                    + ferryx_agent_control_proto::delivery::observe_deadline(0)
        );
        assert!(request_timeout(&send) > std::time::Duration::from_secs(21));
    }
}

#[cfg(all(test, unix))]
mod desktop_presence_tests {
    use super::*;

    #[derive(Clone)]
    struct TestLifecycle;

    impl DaemonLifecycle for TestLifecycle {
        async fn connect_or_spawn(client: &DaemonClient<Self>) -> Result<DaemonStream, IpcError> {
            DaemonClient::<Self>::connect_socket(&client.socket_path)
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        }
        async fn classify_silent_handshake(_socket_path: &Path) -> IpcError {
            IpcError::new(IpcErrorCode::DaemonBusy, "silent handshake")
        }
        async fn report_daemon_busy(_error: &IpcError) {}
        async fn enter_update_pending(
            _client: &DaemonClient<Self>,
            _running_version: Option<String>,
        ) -> IpcError {
            IpcError::new(IpcErrorCode::DaemonUpgradeRequired, "update pending")
        }
        fn trigger_upgrade_if_stale(
            _client: &DaemonClient<Self>,
            _daemon_version: Option<String>,
            _daemon_mtime_ms: Option<u64>,
        ) {
        }
    }

    #[tokio::test]
    async fn a_daemon_without_the_capability_never_receives_a_launch_profile() {
        for one_shot in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("profile.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let client = DaemonClient::<TestLifecycle>::new_with_socket(socket);
            let peer = async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                lines.next_line().await.unwrap().unwrap();
                let ok = json!({
                    "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                    "pid": 1, "epoch": 1, "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
                });
                writer
                    .write_all(format!("{ok}\n").as_bytes())
                    .await
                    .unwrap();
                assert_eq!(lines.next_line().await.unwrap(), None, "nothing was sent");
            };
            let request = DaemonRequest::AgentControl {
                request: ferryx_agent_control_proto::AgentControlOp::Spawn {
                    agent: "claude".into(),
                    cwd: "/repo".into(),
                    workspace_id: None,
                    parent_session_id: None,
                    name: None,
                    prompt: None,
                    command: None,
                    args: Vec::new(),
                    profile: Some(ferryx_agent_control_proto::LaunchProfile {
                        role: ferryx_agent_control_proto::LaunchRole::Worker,
                        instructions_file: None,
                        mcp_servers: Vec::new(),
                        permission: None,
                        env: Default::default(),
                        hub_env: Default::default(),
                        vault: false,
                    }),
                    request_id: "profiled".into(),
                },
                host_id: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            };
            let send = async {
                if one_shot {
                    client.send_request_one_shot(request).await
                } else {
                    client.send_request(request).await
                }
            };

            let (sent, ()) =
                tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(send, peer) })
                    .await
                    .expect("the exchange is bounded");

            assert_eq!(
                sent.expect_err("refused").code,
                IpcErrorCode::Unsupported,
                "one-shot {one_shot}"
            );
        }
    }

    #[tokio::test]
    async fn update_desktop_presence_uses_new_request_and_falls_back_on_legacy_daemon() {
        for legacy in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("presence.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let client = DaemonClient::<TestLifecycle>::new_with_socket(socket);
            let peer = async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let handshake: DaemonRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
                let ok = json!({
                    "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                    "pid": 1, "epoch": 1, "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
                });
                writer
                    .write_all(format!("{ok}\n").as_bytes())
                    .await
                    .unwrap();

                let req: DaemonRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(matches!(req, DaemonRequest::UpdateDesktopPresence { .. }));
                if !legacy {
                    writer
                        .write_all(
                            format!(
                                "{}\n",
                                serde_json::to_string(&DaemonResponse::UpdateDesktopPresenceOk)
                                    .unwrap()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else {
                    writer
                        .write_all(b"{\"type\":\"error\",\"message\":\"Malformed request\"}\n")
                        .await
                        .unwrap();
                    let fallback: DaemonRequest =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert!(matches!(
                        fallback,
                        DaemonRequest::RemoteSetWindowFocused { focused: true }
                    ));
                    writer
                        .write_all(
                            format!(
                                "{}\n",
                                serde_json::to_string(&DaemonResponse::RemoteSetWindowFocusedOk)
                                    .unwrap()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            };
            let mut windows = ferryx_notify::DesktopPresenceMap::new();
            windows.set_focus("main", true, 100);
            let action = client.update_desktop_presence(DesktopPresenceUpdate {
                any_focused: true,
                active_recently: true,
                observed_session: Some("local:s1".into()),
                windows,
                privacy_silence: false,
            });
            let (_, res) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
                    .await
                    .unwrap();
            res.expect("update_desktop_presence should succeed");
        }
    }
}

#[cfg(test)]
mod daemon_restart_tolerance_tests {
    use super::*;
    use ferryx_agent_control_proto::{AgentControlOp, HostResourcesPayload};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn daemon_restart_tolerance_wait_constants_and_resolution() {
        assert_eq!(DAEMON_RESTART_WAIT, Duration::from_secs(30));
        assert_eq!(
            resolve_daemon_restart_wait(None, None, false),
            Duration::from_secs(30)
        );
        assert_eq!(
            resolve_daemon_restart_wait(Some(1500), Some("5000"), false),
            Duration::from_millis(1500)
        );
        assert_eq!(
            resolve_daemon_restart_wait(None, Some(" 4200 "), false),
            Duration::from_millis(4200)
        );
        assert_eq!(
            resolve_daemon_restart_wait(None, Some("not-a-number"), false),
            Duration::from_secs(30)
        );
        assert_eq!(
            resolve_daemon_restart_wait(Some(1500), Some("5000"), true),
            Duration::ZERO
        );

        let mut backoff = RESTART_BACKOFF_INITIAL;
        assert_eq!(backoff, Duration::from_millis(50));
        for _ in 0..10 {
            backoff = next_restart_backoff(backoff);
        }
        assert_eq!(backoff, RESTART_BACKOFF_MAX);
    }

    #[test]
    fn daemon_restart_tolerance_retry_safe_classification() {
        let wrap = |op: AgentControlOp| DaemonRequest::AgentControl {
            request: op,
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };

        // Read-only AgentControl operations must be retry-safe.
        assert!(request_is_retry_safe(&wrap(AgentControlOp::List)));
        assert!(request_is_retry_safe(&wrap(AgentControlOp::Read {
            session_id: "s1".into(),
        })));
        assert!(request_is_retry_safe(&wrap(AgentControlOp::Events {
            instance: None,
            after: 0,
        })));
        assert!(request_is_retry_safe(&wrap(AgentControlOp::Wait {
            session_id: "s1".into(),
            until: "idle".into(),
            instance: None,
            after_revision: None,
            after: 0,
            timeout_ms: 1000,
        })));
        assert!(request_is_retry_safe(&wrap(AgentControlOp::WaitMulti {
            session_ids: vec!["s1".into(), "s2".into()],
            mode: ferryx_agent_control_proto::WaitMode::Any,
            until: "idle".into(),
            timeout_ms: 1000,
        })));
        assert!(request_is_retry_safe(&wrap(AgentControlOp::HostResources(
            HostResourcesPayload {
                request_id: "hr-1".into(),
            }
        ))));

        // Mutating AgentControl operations must NOT be auto-replayed after write.
        assert!(!request_is_retry_safe(&wrap(AgentControlOp::Send {
            session_id: "s1".into(),
            text: "hello".into(),
            request_id: Some("req-1".into()),
            expected_conversation_id: None,
        })));
        assert!(!request_is_retry_safe(&wrap(AgentControlOp::Deliver {
            session_id: "s1".into(),
            text: "hello".into(),
            request_id: "req-2".into(),
            observe_ms: 0,
            expected_conversation_id: None,
        })));
        assert!(!request_is_retry_safe(&wrap(AgentControlOp::Spawn {
            agent: "codex".into(),
            cwd: "/tmp".into(),
            workspace_id: None,
            parent_session_id: None,
            name: None,
            prompt: None,
            command: None,
            args: Vec::new(),
            request_id: "req-spawn-1".into(),
            profile: None,
        })));
        assert!(!request_is_retry_safe(&wrap(AgentControlOp::Stop {
            session_id: "s1".into(),
            request_id: None,
        })));
        assert!(!request_is_retry_safe(&wrap(AgentControlOp::Acknowledge {
            session_id: "s1".into(),
            expected_episode: None,
        })));

        // Spawn idempotency cache in SessionService is in-memory only and does not
        // survive a daemon restart, so Spawn must NOT be auto-replayed after write.
        let spawn = DaemonRequest::Spawn {
            client_request_id: "spawn-req-1".into(),
            workspace_id: "ws-1".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            startup: None,
            session_id: None,
            local_split: None,
        };
        assert!(!request_is_retry_safe(&spawn));
    }

    #[cfg(unix)]
    async fn accept_handshake_unix(
        listener: &tokio::net::UnixListener,
    ) -> (
        tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        let (stream, _) = listener.accept().await.expect("accept unix connection");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let handshake_line = lines
            .next_line()
            .await
            .expect("read handshake line")
            .expect("handshake EOF");
        let handshake: DaemonRequest =
            serde_json::from_str(&handshake_line).expect("parse handshake");
        assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
        let ok = json!({
            "type": "handshakeOk",
            "version": DAEMON_PROTOCOL_VERSION,
            "pid": std::process::id(),
            "epoch": 2,
            "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
        });
        writer
            .write_all(format!("{ok}\n").as_bytes())
            .await
            .expect("write handshakeOk");
        writer.flush().await.expect("flush handshakeOk");
        (lines, writer)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_restart_tolerance_recovers_agent_control_list_after_2500ms_restart() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let server_socket = socket.clone();

        let server = tokio::spawn(async move {
            // Simulate daemon being down / restarting for 2.5 seconds.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let listener = tokio::net::UnixListener::bind(&server_socket).unwrap();

            // Repeated interruption: accept connection, complete handshake, receive
            // AgentControlOp::List, then drop before replying (mid-restart cut).
            let (mut lines1, writer1) = accept_handshake_unix(&listener).await;
            let req1: DaemonRequest =
                serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                req1,
                DaemonRequest::AgentControl {
                    request: AgentControlOp::List,
                    ..
                }
            ));
            drop(writer1);
            drop(lines1);

            // Second attempt succeeds after the restarted daemon stabilizes.
            let (mut lines2, mut writer2) = accept_handshake_unix(&listener).await;
            let req2: DaemonRequest =
                serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                req2,
                DaemonRequest::AgentControl {
                    request: AgentControlOp::List,
                    ..
                }
            ));
            let reply = serde_json::to_string(&DaemonResponse::AgentControlOk {
                result: json!({ "sessions": ["s-restarted"], "recovered": true }),
            })
            .unwrap();
            writer2
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            writer2.flush().await.unwrap();
        });

        let started = Instant::now();
        let client =
            DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(socket, DAEMON_RESTART_WAIT);
        let response = client
            .send_request_one_shot(DaemonRequest::AgentControl {
                request: AgentControlOp::List,
                host_id: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await
            .expect("retry-safe AgentControlOp::List should recover across 2.5s daemon restart");
        let elapsed = started.elapsed();

        server.await.unwrap();
        assert!(
            elapsed >= Duration::from_millis(2400) && elapsed < Duration::from_secs(10),
            "expected recovery shortly after 2.5s restart, took {elapsed:?}"
        );
        match response {
            DaemonResponse::AgentControlOk { result } => {
                assert_eq!(result["recovered"], json!(true));
                assert_eq!(result["sessions"], json!(["s-restarted"]));
            }
            other => panic!("expected AgentControlOk, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_request_that_waits_on_another_machine_leaves_the_shared_connection_free() {
        type Pending = fn(Arc<DaemonClient<ConnectOnlyLifecycle>>) -> tokio::task::JoinHandle<()>;
        let waiting: [Pending; 3] = [
            |client| {
                tokio::spawn(async move {
                    let _ = client.layout_put("ssh:host", None, 0, Vec::new()).await;
                })
            },
            |client| {
                tokio::spawn(async move {
                    let _ = client
                        .workspace_view_put("ssh:host", 0, None, Vec::new())
                        .await;
                })
            },
            |client| {
                tokio::spawn(async move {
                    let _ = client.remote_session_status("paired:pane").await;
                })
            },
        ];
        for start in waiting {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let client = Arc::new(DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
                socket,
                Duration::ZERO,
            ));

            let pending = start(Arc::clone(&client));
            let (mut held_lines, _held_writer) =
                tokio::time::timeout(Duration::from_secs(5), accept_handshake_unix(&listener))
                    .await
                    .expect("the waiting request must connect");
            tokio::time::timeout(Duration::from_secs(5), held_lines.next_line())
                .await
                .expect("the waiting request must arrive")
                .unwrap()
                .expect("waiting request EOF");

            let server = async {
                let (mut lines, mut writer) = accept_handshake_unix(&listener).await;
                let request: DaemonRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(matches!(request, DaemonRequest::Ping));
                let pong = serde_json::to_string(&DaemonResponse::Pong).unwrap();
                writer
                    .write_all(format!("{pong}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let (_, reply) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(server, client.send_request(DaemonRequest::Ping))
            })
            .await
            .expect("another request must not wait for the unanswered one");
            assert!(matches!(reply, Ok(DaemonResponse::Pong)));
            pending.abort();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_restart_tolerance_non_idempotent_drop_after_write_has_zero_auto_replay() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let received = Arc::new(AtomicUsize::new(0));
        let received_clone = Arc::clone(&received);

        let server = tokio::spawn(async move {
            // Serve up to 2 connections in case a buggy client retries.
            for _ in 0..2 {
                let accept =
                    tokio::time::timeout(Duration::from_millis(400), listener.accept()).await;
                let Ok(Ok((stream, _))) = accept else {
                    break;
                };
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let Some(Ok(handshake_line)) = lines.next_line().await.transpose() else {
                    continue;
                };
                let handshake: DaemonRequest = serde_json::from_str(&handshake_line).unwrap();
                assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
                let ok = json!({
                    "type": "handshakeOk",
                    "version": DAEMON_PROTOCOL_VERSION,
                    "pid": std::process::id(),
                    "epoch": 3,
                    "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
                });
                writer
                    .write_all(format!("{ok}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
                if let Ok(Some(_req_line)) = lines.next_line().await {
                    received_clone.fetch_add(1, Ordering::SeqCst);
                    // Drop immediately after receiving request bytes without replying.
                }
            }
        });

        let client =
            DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(socket, DAEMON_RESTART_WAIT);
        let error = client
            .send_request_one_shot(DaemonRequest::AgentControl {
                request: AgentControlOp::Send {
                    session_id: "s1".into(),
                    text: "rm -rf /tmp/never-replay".into(),
                    request_id: Some("send-once-1".into()),
                    expected_conversation_id: None,
                },
                host_id: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await
            .expect_err("post-write drop of non-idempotent Send must fail with ambiguousDelivery");

        server.await.unwrap();
        assert!(
            delivery_outcome_unknown(&error),
            "expected ambiguousDelivery / delivery_outcome_unknown, got {error:?}"
        );
        assert_eq!(
            received.load(Ordering::SeqCst),
            1,
            "non-idempotent op dropped after write must have ZERO auto-replay"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_restart_tolerance_permission_denied_fails_fast_without_waiting_30s() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses mode 0o000 permissions on Unix; skip only if running as uid 0.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o000)).unwrap();

        let started = Instant::now();
        let client = DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
            socket.clone(),
            DAEMON_RESTART_WAIT,
        );
        let err = client
            .send_request_one_shot(DaemonRequest::AgentControl {
                request: AgentControlOp::List,
                host_id: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await
            .expect_err("0o000 socket must return DaemonAccessDenied");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "PermissionDenied must fail fast without entering 30s backoff loop, took {elapsed:?}"
        );
        assert_eq!(err.code, IpcErrorCode::DaemonAccessDenied);
        assert!(
            !err.message.to_ascii_lowercase().contains("start"),
            "DaemonAccessDenied must never tell user to start the daemon: {}",
            err.message
        );

        let paired_err = client.paired_host_unreachable().await;
        assert_eq!(paired_err.code, DAEMON_ACCESS_DENIED);
        assert!(!paired_err.message.to_ascii_lowercase().contains("start"));

        // Distinct from missing socket -> DAEMON_NOT_RUNNING.
        let missing_client = DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
            root.path().join("missing.sock"),
            Duration::ZERO,
        );
        let missing_paired = missing_client.paired_host_unreachable().await;
        assert_eq!(missing_paired.code, DAEMON_NOT_RUNNING);

        // Restore permissions so tempdir cleanup succeeds cleanly.
        let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
    }

    #[tokio::test]
    async fn daemon_restart_tolerance_windows_loopback_port_and_token_restart() {
        // Exercises the Windows loopback daemon.port + daemon.token rotation protocol
        // portably on all OS targets: straddled old-token rejection is classified as
        // transport_pair_is_stale -> bounded backoff retry reads new port/token -> succeeds.
        let dir = tempfile::tempdir().unwrap();
        let port_path = dir.path().join("daemon.port");
        let token_path = dir.path().join("daemon.token");

        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_port = old_listener.local_addr().unwrap().port();
        fs::write(&port_path, old_port.to_string()).unwrap();
        fs::write(&token_path, "old-token-v1").unwrap();

        let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_port = new_listener.local_addr().unwrap().port();

        let port_path_server = port_path.clone();
        let token_path_server = token_path.clone();
        let server = tokio::spawn(async move {
            // Attempt 1 hits old listener which simulates a straddled token mismatch during restart.
            let (stream, _) = old_listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let hs: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(hs, DaemonRequest::Handshake { .. }));
            let rejected = serde_json::to_string(&DaemonResponse::Error {
                code: Some(TRANSPORT_UNAUTHORIZED_CODE.into()),
                message: "invalid transport token".into(),
                details: None,
            })
            .unwrap();
            writer
                .write_all(format!("{rejected}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
            drop(old_listener);

            // Daemon finishes restarting and writes fresh daemon.token + daemon.port.
            tokio::time::sleep(Duration::from_millis(120)).await;
            fs::write(&token_path_server, "new-token-v2").unwrap();
            fs::write(&port_path_server, new_port.to_string()).unwrap();

            // Attempt 2 connects to new_port with new-token-v2 and runs AgentControlOp::List.
            let (stream2, _) = new_listener.accept().await.unwrap();
            let (reader2, mut writer2) = stream2.into_split();
            let mut lines2 = BufReader::new(reader2).lines();
            let hs2: DaemonRequest =
                serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
            match hs2 {
                DaemonRequest::Handshake { token, .. } => {
                    assert_eq!(token.as_deref(), Some("new-token-v2"));
                }
                other => panic!("expected Handshake, got {other:?}"),
            }
            let ok = json!({
                "type": "handshakeOk",
                "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(),
                "epoch": 9,
                "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            writer2
                .write_all(format!("{ok}\n").as_bytes())
                .await
                .unwrap();
            let req2: DaemonRequest =
                serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                req2,
                DaemonRequest::AgentControl {
                    request: AgentControlOp::List,
                    ..
                }
            ));
            let resp = serde_json::to_string(&DaemonResponse::AgentControlOk {
                result: json!({ "windowsLoopbackRecovered": true }),
            })
            .unwrap();
            writer2
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer2.flush().await.unwrap();
        });

        let deadline = Instant::now() + DAEMON_RESTART_WAIT;
        let mut backoff = RESTART_BACKOFF_INITIAL;
        let mut stale_rejections = 0usize;
        let recovered_payload = loop {
            let port: u16 = fs::read_to_string(&port_path)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let token = read_transport_token_for(&port_path)
                .unwrap_or_else(|| fs::read_to_string(&token_path).unwrap().trim().to_string());
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            if let Ok(stream) = tokio::net::TcpStream::connect(addr).await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let hs = serde_json::to_string(&DaemonRequest::Handshake {
                    version: DAEMON_PROTOCOL_VERSION,
                    token: Some(token),
                })
                .unwrap();
                writer
                    .write_all(format!("{hs}\n").as_bytes())
                    .await
                    .unwrap();
                let line = lines.next_line().await.unwrap().unwrap();
                match serde_json::from_str::<DaemonResponse>(&line).unwrap() {
                    DaemonResponse::Error { code, message, .. } => {
                        let err = handshake_error_for_response(message, code.as_deref());
                        assert!(transport_pair_is_stale(&err));
                        stale_rejections += 1;
                    }
                    DaemonResponse::HandshakeOk { .. } => {
                        let req = serde_json::to_string(&DaemonRequest::AgentControl {
                            request: AgentControlOp::List,
                            host_id: None,
                            supervisor_fence: None,
                            supervisor_account: None,
                            supervisor_id: None,
                        })
                        .unwrap();
                        writer
                            .write_all(format!("{req}\n").as_bytes())
                            .await
                            .unwrap();
                        let resp_line = lines.next_line().await.unwrap().unwrap();
                        match serde_json::from_str::<DaemonResponse>(&resp_line).unwrap() {
                            DaemonResponse::AgentControlOk { result } => break result,
                            other => panic!("unexpected response: {other:?}"),
                        }
                    }
                    other => panic!("unexpected handshake response: {other:?}"),
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for loopback restart"
            );
            tokio::time::sleep(backoff).await;
            backoff = next_restart_backoff(backoff);
        };

        server.await.unwrap();
        assert_eq!(stale_rejections, 1);
        assert_eq!(recovered_payload["windowsLoopbackRecovered"], json!(true));
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn daemon_restart_tolerance_windows_existing_only_recovers_after_port_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let port_path = dir.path().join("daemon.port");
        let token_path = dir.path().join("daemon.token");
        let server_port_path = port_path.clone();
        let server_token_path = token_path.clone();

        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            fs::write(&server_token_path, "win-restart-tok").unwrap();
            fs::write(&server_port_path, port.to_string()).unwrap();

            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let hs: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(hs, DaemonRequest::Handshake { .. }));
            let ok = json!({
                "type": "handshakeOk",
                "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(),
                "epoch": 4,
                "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            writer
                .write_all(format!("{ok}\n").as_bytes())
                .await
                .unwrap();
            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                req,
                DaemonRequest::AgentControl {
                    request: AgentControlOp::List,
                    ..
                }
            ));
            let resp = serde_json::to_string(&DaemonResponse::AgentControlOk {
                result: json!({ "ok": true }),
            })
            .unwrap();
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
        });

        let client =
            DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(port_path, DAEMON_RESTART_WAIT);
        let resp = client
            .send_request_one_shot(DaemonRequest::AgentControl {
                request: AgentControlOp::List,
                host_id: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await
            .expect("Windows existing_only client should recover across port/token restart");
        server.await.unwrap();
        assert!(matches!(resp, DaemonResponse::AgentControlOk { .. }));
    }
}

#[cfg(all(test, unix))]
mod request_connection_pool_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

    fn handshake_ok_line() -> String {
        let mut s = serde_json::to_string(&DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 11,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            capabilities: vec![HANDSHAKE_FULL_CAPABILITIES_V1.to_string()],
            admission_time_unix_ms: None,
        })
        .unwrap();
        s.push('\n');
        s
    }

    #[tokio::test]
    async fn request_pool_runs_concurrent_requests_without_hol_blocking_and_reuses_idle() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pool.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let handshakes = Arc::new(AtomicUsize::new(0));
        let slow_entered = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let hs_counter = Arc::clone(&handshakes);
        let slow_entered_srv = Arc::clone(&slow_entered);
        let release_slow_srv = Arc::clone(&release_slow);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let hs_counter = Arc::clone(&hs_counter);
                let slow_entered_srv = Arc::clone(&slow_entered_srv);
                let release_slow_srv = Arc::clone(&release_slow_srv);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                        let reply = match req {
                            DaemonRequest::Handshake { .. } => {
                                hs_counter.fetch_add(1, Ordering::SeqCst);
                                handshake_ok_line()
                            }
                            DaemonRequest::ListSessions => {
                                slow_entered_srv.notify_one();
                                release_slow_srv.notified().await;
                                let mut s =
                                    serde_json::to_string(&DaemonResponse::ListSessionsOk {
                                        epoch: 11,
                                        sessions: Vec::new(),
                                    })
                                    .unwrap();
                                s.push('\n');
                                s
                            }
                            DaemonRequest::Ping => {
                                let mut s = serde_json::to_string(&DaemonResponse::Pong).unwrap();
                                s.push('\n');
                                s
                            }
                            other => panic!("unexpected request: {other:?}"),
                        };
                        if writer.write_all(reply.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);
        let slow_client = client.clone();
        let slow_task =
            tokio::spawn(
                async move { slow_client.send_request(DaemonRequest::ListSessions).await },
            );
        slow_entered.notified().await;

        // While the slow request is blocked in flight, 7 concurrent Pings must complete without
        // head-of-line blocking.
        let mut fast_tasks = Vec::new();
        for _ in 0..7 {
            let c = client.clone();
            fast_tasks.push(tokio::spawn(async move {
                c.send_request(DaemonRequest::Ping).await
            }));
        }
        for task in fast_tasks {
            let resp = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .expect("fast Ping must not block behind slow ListSessions")
                .unwrap()
                .unwrap();
            assert!(matches!(resp, DaemonResponse::Pong));
        }

        // Release the slow request and verify all 8 connections are now reusable without new handshakes.
        release_slow.notify_one();
        let slow_resp = slow_task.await.unwrap().unwrap();
        assert!(matches!(slow_resp, DaemonResponse::ListSessionsOk { .. }));

        let hs_after_first_burst = handshakes.load(Ordering::SeqCst);
        assert!(
            hs_after_first_burst <= REQUEST_CONNECTION_POOL_SIZE,
            "handshakes ({hs_after_first_burst}) must stay within pool bound ({REQUEST_CONNECTION_POOL_SIZE})"
        );

        let mut reuse_tasks = Vec::new();
        for _ in 0..8 {
            let c = client.clone();
            reuse_tasks.push(tokio::spawn(async move {
                c.send_request(DaemonRequest::Ping).await
            }));
        }
        for task in reuse_tasks {
            assert!(matches!(task.await.unwrap().unwrap(), DaemonResponse::Pong));
        }
        assert_eq!(
            handshakes.load(Ordering::SeqCst),
            hs_after_first_burst,
            "second burst should reuse warm pooled connections with zero new handshakes"
        );

        server.abort();
    }

    #[tokio::test]
    async fn request_pool_invalidates_stale_connections_and_recovers_broken_idle_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pool-recover.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let accept_count = Arc::new(AtomicUsize::new(0));
        let accept_count_srv = Arc::clone(&accept_count);
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_no = accept_count_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    let mut served = 0usize;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                        match req {
                            DaemonRequest::Handshake { .. } => {
                                let _ = writer.write_all(handshake_ok_line().as_bytes()).await;
                            }
                            DaemonRequest::Ping => {
                                served += 1;
                                // First connection drops silently after serving its first Ping.
                                if conn_no == 0 && served > 1 {
                                    break;
                                }
                                let mut s = serde_json::to_string(&DaemonResponse::Pong).unwrap();
                                s.push('\n');
                                let _ = writer.write_all(s.as_bytes()).await;
                                if conn_no == 0 {
                                    break;
                                }
                            }
                            other => panic!("unexpected request: {other:?}"),
                        }
                    }
                });
            }
        });

        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);
        // First Ping warms connection #0, which the server then closes.
        assert!(matches!(
            client.send_request(DaemonRequest::Ping).await.unwrap(),
            DaemonResponse::Pong
        ));
        // Second Ping transparently recovers from the dead idle socket on a fresh connection.
        assert!(matches!(
            client.send_request(DaemonRequest::Ping).await.unwrap(),
            DaemonResponse::Pong
        ));
        assert!(accept_count.load(Ordering::SeqCst) >= 2);

        // Invalidation clears both primary slot and idle pool.
        client.invalidate_cached_connections().await;
        assert!(client.connection.lock().await.is_none());
        assert_eq!(client.request_connections.idle_len(), 0);

        server.abort();
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_request_connection_pool_concurrency() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("bench-pool.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                        let reply = match req {
                            DaemonRequest::Handshake { .. } => handshake_ok_line(),
                            DaemonRequest::ListSessions => {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                let mut s =
                                    serde_json::to_string(&DaemonResponse::ListSessionsOk {
                                        epoch: 11,
                                        sessions: Vec::new(),
                                    })
                                    .unwrap();
                                s.push('\n');
                                s
                            }
                            DaemonRequest::Ping => {
                                let mut s = serde_json::to_string(&DaemonResponse::Pong).unwrap();
                                s.push('\n');
                                s
                            }
                            _ => continue,
                        };
                        if writer.write_all(reply.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);
        // Warm up 8 connections.
        let mut warm = Vec::new();
        for _ in 0..8 {
            let c = client.clone();
            warm.push(tokio::spawn(async move {
                c.send_request(DaemonRequest::Ping).await.unwrap();
            }));
        }
        for w in warm {
            w.await.unwrap();
        }

        let slow_c = client.clone();
        let slow = tokio::spawn(async move {
            slow_c
                .send_request(DaemonRequest::ListSessions)
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(2)).await;

        let mut fast_latencies_us = Vec::with_capacity(56);
        let t_total = std::time::Instant::now();
        for _ in 0..8 {
            let mut batch = Vec::with_capacity(7);
            for _ in 0..7 {
                let c = client.clone();
                batch.push(tokio::spawn(async move {
                    let t0 = std::time::Instant::now();
                    let _ = c.send_request(DaemonRequest::Ping).await.unwrap();
                    t0.elapsed().as_micros() as u64
                }));
            }
            for h in batch {
                fast_latencies_us.push(h.await.unwrap());
            }
        }
        let fast_total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let _ = slow.await.unwrap();
        fast_latencies_us.sort_unstable();
        let p50 = fast_latencies_us[fast_latencies_us.len() / 2];
        let p99 = fast_latencies_us[(fast_latencies_us.len() * 99) / 100];
        println!(
            "10WH_BENCH daemon_client_request_pool fast_p50_us={p50} fast_p99_us={p99} fast_56_total_ms={fast_total_ms:.2}"
        );

        server.abort();
    }
}

#[cfg(test)]
mod paired_tcp_forward_attach_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn attach_paired_tcp_forward_preserves_bytes_buffered_after_ok_newline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            // 1. Handshake
            reader.read_line(&mut line).await.unwrap();
            let hs_ok = serde_json::json!({
                "type": "handshakeOk",
                "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(),
                "epoch": 1,
                "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            write_half
                .write_all(format!("{hs_ok}\n").as_bytes())
                .await
                .unwrap();
            write_half.flush().await.unwrap();

            // 2. PairedTcpForwardAttach
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let req: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(
                req,
                DaemonRequest::PairedTcpForwardAttach {
                    remote_port: 5173,
                    ..
                }
            ));

            // Write PairedTcpForwardAttachOk\n PLUS immediate server-banner bytes in ONE syscall
            // so client-side BufReader prefetches them past the newline!
            let mut combined =
                serde_json::to_vec(&DaemonResponse::PairedTcpForwardAttachOk).unwrap();
            combined.push(b'\n');
            combined.extend_from_slice(b"SSH-2.0-BANNER\r\n");
            write_half.write_all(&combined).await.unwrap();
            write_half.flush().await.unwrap();

            // Echo client payload back
            let mut buf = [0u8; 4];
            reader.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"PING");
            write_half.write_all(b"PONG").await.unwrap();
            write_half.flush().await.unwrap();
        });

        let client =
            DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(sock, Duration::from_secs(2));
        let mut forward = client
            .attach_paired_tcp_forward(
                "host-pro".into(),
                crate::scoped_contracts::Epoch(3),
                "127.0.0.1".into(),
                5173,
            )
            .await
            .expect("attach paired tcp forward");

        // Must receive the exact prefetched banner bytes — zero data loss!
        let mut banner = [0u8; 16];
        forward.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"SSH-2.0-BANNER\r\n");

        forward.write_all(b"PING").await.unwrap();
        forward.flush().await.unwrap();
        let mut pong = [0u8; 4];
        forward.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"PONG");
        server.await.unwrap();
    }
}
