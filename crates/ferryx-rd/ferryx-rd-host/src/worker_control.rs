//! Authenticated loopback control channel for a service-owned Windows session worker.
//!
//! When the LocalSystem `MahoRDHost` service runs a `SYSTEM` capture/input worker inside the
//! active console session, the unprivileged (`LeastPrivilege`) `ferryx-daemon` running for the
//! logged-on user cannot directly open `%ProgramData%\MahoRD\host-authorizations.json` (which is
//! restricted to `SYSTEM` and `Administrators`). Instead, the worker exposes this loopback JSON
//! control server authenticated by a per-start random bearer token written to a session-scoped
//! file whose DACL grants read access only to `SYSTEM`, `Administrators`, and the console user
//! logged into that session.
//!
//! Keeping the protocol and server target-independent lets every control operation, rejection
//! path, and daemon delegation path run under unit tests on every platform.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferryx_rd_proto::PairingTrust;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::guests::GuestRegistry;
use crate::mic_hub::MicMixerHub;
use crate::session::{PairingRecord, PairingStore};

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const SERVER_IO_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Published discovery record for one running session worker's loopback control endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlEndpoint {
    pub pid: u32,
    pub session_id: u32,
    pub control_port: u16,
    pub token: String,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub host_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlSession {
    pub session_id: String,
    pub client_name: String,
    /// Whether this guest took control, which leaves every other one view-only.
    #[serde(default)]
    pub in_control: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlPending {
    pub request_id: String,
    pub client_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlStatus {
    pub tcp_port: u16,
    pub udp_port: u16,
    pub host_name: String,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub sessions: Vec<WorkerControlSession>,
    pub pending: Vec<WorkerControlPending>,
    /// Whether guests may talk into the virtual microphone; an older worker
    /// omits it and never grants it.
    #[serde(default)]
    pub allow_microphone: bool,
    /// The worker's virtual microphone; an older worker has none.
    #[serde(default)]
    pub mic: Option<WorkerControlMicStatus>,
}

/// The virtual microphone of a session worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlMicStatus {
    /// [`ferryx_rd_proto::MicSinkState`] as its wire value.
    pub sink: u8,
    /// Device names of the guests talking into it.
    pub active_guests: Vec<String>,
}

/// A worker's microphone grant and the mixer it governs.
pub struct WorkerControlMic {
    pub allow_microphone: Arc<AtomicBool>,
    pub hub: Arc<MicMixerHub>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerControlPairGrant {
    pub pairing_id: String,
    pub key: [u8; 32],
    pub host_name: String,
    pub tcp_port: u16,
    pub udp_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum WorkerControlOp {
    Status,
    SetPolicy {
        #[serde(rename = "allowInput")]
        allow_input: bool,
        #[serde(rename = "allowClipboard")]
        allow_clipboard: bool,
        #[serde(rename = "disconnectExisting")]
        disconnect_existing: bool,
        /// An older daemon omits it, which leaves the microphone ungranted.
        #[serde(default, rename = "allowMicrophone")]
        allow_microphone: bool,
    },
    /// Probes the virtual microphone again after it was installed or removed.
    RefreshMic,
    /// Takes control back for the local user: nobody owns input and every session ends.
    RevokeAllControl,
    EnsurePairing {
        #[serde(rename = "pairingId")]
        pairing_id: String,
        #[serde(rename = "deviceName")]
        device_name: String,
    },
    RevokePairing {
        #[serde(rename = "pairingId")]
        pairing_id: String,
    },
    Respond {
        #[serde(rename = "requestId")]
        request_id: String,
        approve: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthenticatedRequest {
    token: String,
    #[serde(flatten)]
    op: WorkerControlOp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WorkerControlPayload {
    Status(WorkerControlStatus),
    Pair(WorkerControlPairGrant),
    Revoked {
        revoked: bool,
        kicked: usize,
    },
    Responded {
        answered: bool,
        status: WorkerControlStatus,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "camelCase")]
enum WireResponse {
    #[serde(rename = "ok")]
    Ok { payload: WorkerControlPayload },
    #[serde(rename = "err")]
    Err { code: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerControlError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for WorkerControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorkerControlError {}

struct ServerContext {
    token: String,
    host_name: String,
    tcp_port: u16,
    udp_port: u16,
    store: PairingStore,
    registry: Arc<GuestRegistry>,
    allow_input: Arc<AtomicBool>,
    allow_clipboard: Arc<AtomicBool>,
    mic: Option<WorkerControlMic>,
}

/// Loopback control listener owned by a running RD host worker.
pub struct WorkerControlServer {
    endpoint: WorkerControlEndpoint,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerControlServer {
    #[allow(clippy::too_many_arguments)]
    pub fn bind(
        host_name: String,
        tcp_port: u16,
        udp_port: u16,
        session_id: u32,
        store: PairingStore,
        registry: Arc<GuestRegistry>,
        allow_input: Arc<AtomicBool>,
        allow_clipboard: Arc<AtomicBool>,
        mic: Option<WorkerControlMic>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let control_port = listener.local_addr()?.port();
        let token = generate_token();
        let endpoint = WorkerControlEndpoint {
            pid: std::process::id(),
            session_id,
            control_port,
            token: token.clone(),
            tcp_port,
            udp_port,
            host_name: host_name.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let ctx = Arc::new(ServerContext {
            token,
            host_name,
            tcp_port,
            udp_port,
            store,
            registry,
            allow_input,
            allow_clipboard,
            mic,
        });
        let thread = std::thread::Builder::new()
            .name("ferryx-rd-worker-control".into())
            .spawn(move || serve_loop(listener, ctx, thread_stop))?;
        Ok(Self {
            endpoint,
            stop,
            thread: Some(thread),
        })
    }

    pub fn endpoint(&self) -> WorkerControlEndpoint {
        self.endpoint.clone()
    }

    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // Wake the blocking `accept()` on loopback.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.endpoint.control_port)),
            Duration::from_millis(200),
        );
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerControlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve_loop(listener: TcpListener, ctx: Arc<ServerContext>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                handle_connection(stream, &ctx);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    tracing::warn!(%error, "worker control accept failed");
                }
                break;
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, ctx: &ServerContext) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(SERVER_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SERVER_IO_TIMEOUT));

    let response = match read_bounded_line(&stream, MAX_REQUEST_BYTES) {
        Ok(Some(line)) => match serde_json::from_str::<AuthenticatedRequest>(&line) {
            Ok(req) => {
                if !ct_eq(req.token.as_bytes(), ctx.token.as_bytes()) {
                    WireResponse::Err {
                        code: "UNAUTHORIZED".into(),
                        message: "invalid worker control token".into(),
                    }
                } else {
                    dispatch(ctx, req.op)
                }
            }
            Err(error) => WireResponse::Err {
                code: "BAD_REQUEST".into(),
                message: format!("invalid control request: {error}"),
            },
        },
        Ok(None) => return,
        Err(error) => WireResponse::Err {
            code: "BAD_REQUEST".into(),
            message: error.to_string(),
        },
    };

    if let Ok(mut bytes) = serde_json::to_vec(&response) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }
}

fn dispatch(ctx: &ServerContext, op: WorkerControlOp) -> WireResponse {
    match op {
        WorkerControlOp::Status => WireResponse::Ok {
            payload: WorkerControlPayload::Status(snapshot(ctx)),
        },
        WorkerControlOp::SetPolicy {
            allow_input,
            allow_clipboard,
            disconnect_existing,
            allow_microphone,
        } => {
            ctx.allow_input.store(allow_input, Ordering::SeqCst);
            ctx.allow_clipboard.store(allow_clipboard, Ordering::SeqCst);
            if let Some(mic) = &ctx.mic {
                mic.allow_microphone
                    .store(allow_microphone, Ordering::SeqCst);
            }
            if disconnect_existing {
                ctx.registry.kick_all();
            }
            WireResponse::Ok {
                payload: WorkerControlPayload::Status(snapshot(ctx)),
            }
        }
        WorkerControlOp::RefreshMic => {
            if let Some(mic) = &ctx.mic {
                mic.hub.refresh_sink_state();
            }
            WireResponse::Ok {
                payload: WorkerControlPayload::Status(snapshot(ctx)),
            }
        }
        WorkerControlOp::RevokeAllControl => {
            ctx.registry.revoke_all_control();
            WireResponse::Ok {
                payload: WorkerControlPayload::Status(snapshot(ctx)),
            }
        }
        WorkerControlOp::EnsurePairing {
            pairing_id,
            device_name,
        } => match ensure_pairing_record(&ctx.store, &pairing_id, &device_name) {
            Ok(record) => WireResponse::Ok {
                payload: WorkerControlPayload::Pair(WorkerControlPairGrant {
                    pairing_id: record.id,
                    key: record.key,
                    host_name: ctx.host_name.clone(),
                    tcp_port: ctx.tcp_port,
                    udp_port: ctx.udp_port,
                }),
            },
            Err(message) => WireResponse::Err {
                code: "IO_ERROR".into(),
                message,
            },
        },
        WorkerControlOp::RevokePairing { pairing_id } => {
            let revoked = match ctx.store.revoke(&pairing_id) {
                Ok(removed) => removed,
                Err(error) => {
                    return WireResponse::Err {
                        code: "IO_ERROR".into(),
                        message: format!("revoking pairing failed: {error}"),
                    };
                }
            };
            let mut kicked = 0;
            for session in ctx.registry.sessions() {
                if session.pairing_id == pairing_id && ctx.registry.kick(&session.id) {
                    kicked += 1;
                }
            }
            WireResponse::Ok {
                payload: WorkerControlPayload::Revoked { revoked, kicked },
            }
        }
        WorkerControlOp::Respond {
            request_id,
            approve,
        } => {
            let answered = ctx
                .registry
                .respond(&request_id, approve.then_some(PairingTrust::Owner));
            WireResponse::Ok {
                payload: WorkerControlPayload::Responded {
                    answered,
                    status: snapshot(ctx),
                },
            }
        }
    }
}

fn snapshot(ctx: &ServerContext) -> WorkerControlStatus {
    let owner = ctx.registry.control_owner().map(|owner| owner.id);
    let sessions = ctx
        .registry
        .sessions()
        .into_iter()
        .map(|session| WorkerControlSession {
            in_control: owner.as_deref() == Some(session.id.as_str()),
            session_id: session.id,
            client_name: session.name,
        })
        .collect();
    let pending = ctx
        .registry
        .pending_requests()
        .into_iter()
        .map(|request| WorkerControlPending {
            request_id: request.id,
            client_name: request.name,
        })
        .collect();
    WorkerControlStatus {
        tcp_port: ctx.tcp_port,
        udp_port: ctx.udp_port,
        host_name: ctx.host_name.clone(),
        allow_input: ctx.allow_input.load(Ordering::SeqCst),
        allow_clipboard: ctx.allow_clipboard.load(Ordering::SeqCst),
        sessions,
        pending,
        allow_microphone: ctx
            .mic
            .as_ref()
            .is_some_and(|mic| mic.allow_microphone.load(Ordering::SeqCst)),
        mic: ctx.mic.as_ref().map(|mic| WorkerControlMicStatus {
            sink: mic.hub.sink_state() as u8,
            active_guests: mic.hub.active_guest_names(),
        }),
    }
}

fn ensure_pairing_record(
    store: &PairingStore,
    pairing_id: &str,
    device_name: &str,
) -> Result<PairingRecord, String> {
    if pairing_id.trim().is_empty() || pairing_id.len() > 128 {
        return Err("invalid pairing id".into());
    }
    if let Some(record) = store
        .load(pairing_id)
        .map_err(|error| format!("remote desktop pairing store failed: {error}"))?
    {
        store
            .set_authorization(&record.id, PairingTrust::Owner, None)
            .map_err(|error| format!("remote desktop pairing store failed: {error}"))?;
        return Ok(record);
    }
    let mut key = [0_u8; 32];
    rand::rng().fill_bytes(&mut key);
    let record = PairingRecord {
        id: pairing_id.to_owned(),
        name: device_name.to_owned(),
        key,
        added_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0),
    };
    store
        .save(record.clone())
        .map_err(|error| format!("remote desktop pairing store failed: {error}"))?;
    store
        .set_authorization(&record.id, PairingTrust::Owner, None)
        .map_err(|error| format!("remote desktop pairing store failed: {error}"))?;
    Ok(record)
}

/// Client used by `ferryx-daemon` to delegate RD control to a running session worker.
pub struct WorkerControlClient;

impl WorkerControlClient {
    pub fn status(
        endpoint: &WorkerControlEndpoint,
    ) -> Result<WorkerControlStatus, WorkerControlError> {
        match Self::call(endpoint, WorkerControlOp::Status)? {
            WorkerControlPayload::Status(status) => Ok(status),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to status request".into(),
            }),
        }
    }

    pub fn set_policy(
        endpoint: &WorkerControlEndpoint,
        allow_input: bool,
        allow_clipboard: bool,
        allow_microphone: bool,
        disconnect_existing: bool,
    ) -> Result<WorkerControlStatus, WorkerControlError> {
        match Self::call(
            endpoint,
            WorkerControlOp::SetPolicy {
                allow_input,
                allow_clipboard,
                disconnect_existing,
                allow_microphone,
            },
        )? {
            WorkerControlPayload::Status(status) => Ok(status),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to set_policy request".into(),
            }),
        }
    }

    /// Has the worker probe its virtual microphone again. A worker that
    /// predates microphones answers `BAD_REQUEST`.
    pub fn refresh_mic(
        endpoint: &WorkerControlEndpoint,
    ) -> Result<WorkerControlStatus, WorkerControlError> {
        match Self::call(endpoint, WorkerControlOp::RefreshMic)? {
            WorkerControlPayload::Status(status) => Ok(status),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to refresh_mic request".into(),
            }),
        }
    }

    /// Ends every session and frees control; a worker that predates it answers `BAD_REQUEST`.
    pub fn revoke_all_control(
        endpoint: &WorkerControlEndpoint,
    ) -> Result<WorkerControlStatus, WorkerControlError> {
        match Self::call(endpoint, WorkerControlOp::RevokeAllControl)? {
            WorkerControlPayload::Status(status) => Ok(status),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to revoke_all_control request".into(),
            }),
        }
    }

    pub fn ensure_pairing(
        endpoint: &WorkerControlEndpoint,
        pairing_id: &str,
        device_name: &str,
    ) -> Result<WorkerControlPairGrant, WorkerControlError> {
        match Self::call(
            endpoint,
            WorkerControlOp::EnsurePairing {
                pairing_id: pairing_id.to_owned(),
                device_name: device_name.to_owned(),
            },
        )? {
            WorkerControlPayload::Pair(grant) => Ok(grant),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to ensure_pairing request".into(),
            }),
        }
    }

    pub fn revoke_pairing(
        endpoint: &WorkerControlEndpoint,
        pairing_id: &str,
    ) -> Result<(bool, usize), WorkerControlError> {
        match Self::call(
            endpoint,
            WorkerControlOp::RevokePairing {
                pairing_id: pairing_id.to_owned(),
            },
        )? {
            WorkerControlPayload::Revoked { revoked, kicked } => Ok((revoked, kicked)),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to revoke_pairing request".into(),
            }),
        }
    }

    pub fn respond(
        endpoint: &WorkerControlEndpoint,
        request_id: &str,
        approve: bool,
    ) -> Result<(bool, WorkerControlStatus), WorkerControlError> {
        match Self::call(
            endpoint,
            WorkerControlOp::Respond {
                request_id: request_id.to_owned(),
                approve,
            },
        )? {
            WorkerControlPayload::Responded { answered, status } => Ok((answered, status)),
            _ => Err(WorkerControlError {
                code: "PROTOCOL_ERROR".into(),
                message: "unexpected response to respond request".into(),
            }),
        }
    }

    fn call(
        endpoint: &WorkerControlEndpoint,
        op: WorkerControlOp,
    ) -> Result<WorkerControlPayload, WorkerControlError> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.control_port));
        let mut stream =
            TcpStream::connect_timeout(&addr, CLIENT_CONNECT_TIMEOUT).map_err(|error| {
                WorkerControlError {
                    code: "UNREACHABLE".into(),
                    message: error.to_string(),
                }
            })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

        let request = AuthenticatedRequest {
            token: endpoint.token.clone(),
            op,
        };
        let mut wire = serde_json::to_vec(&request).map_err(|error| WorkerControlError {
            code: "SERIALIZE_ERROR".into(),
            message: error.to_string(),
        })?;
        wire.push(b'\n');
        stream
            .write_all(&wire)
            .map_err(|error| WorkerControlError {
                code: "IO_ERROR".into(),
                message: error.to_string(),
            })?;
        stream.flush().map_err(|error| WorkerControlError {
            code: "IO_ERROR".into(),
            message: error.to_string(),
        })?;

        let line = read_bounded_line(&stream, MAX_REQUEST_BYTES)
            .map_err(|error| WorkerControlError {
                code: "IO_ERROR".into(),
                message: error.to_string(),
            })?
            .ok_or_else(|| WorkerControlError {
                code: "EOF".into(),
                message: "worker control closed connection without replying".into(),
            })?;
        match serde_json::from_str::<WireResponse>(&line).map_err(|error| WorkerControlError {
            code: "PROTOCOL_ERROR".into(),
            message: error.to_string(),
        })? {
            WireResponse::Ok { payload } => Ok(payload),
            WireResponse::Err { code, message } => Err(WorkerControlError { code, message }),
        }
    }
}

fn read_bounded_line(stream: &TcpStream, max_bytes: usize) -> io::Result<Option<String>> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(newline) = available.iter().position(|&b| b == b'\n') {
            if total + newline > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control message exceeds maximum size",
                ));
            }
            buf.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            break;
        }
        if total + available.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control message exceeds maximum size",
            ));
        }
        let len = available.len();
        buf.extend_from_slice(available);
        total += len;
        reader.consume(len);
    }
    let line = String::from_utf8(buf)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    Ok(Some(line.trim_end_matches('\r').to_owned()))
}

fn generate_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_store(name: &str) -> (PathBuf, PairingStore) {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-worker-control-{name}-{}-{}",
            std::process::id(),
            generate_token().get(..8).unwrap_or("0")
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("host-authorizations.json");
        (dir, PairingStore::new(path))
    }

    #[test]
    fn control_round_trip_status_policy_pairing_and_revocation() {
        let (dir, store) = temp_store("roundtrip");
        let registry = Arc::new(GuestRegistry::with_store(store.clone()));
        let allow_input = Arc::new(AtomicBool::new(true));
        let allow_clipboard = Arc::new(AtomicBool::new(true));
        let allow_microphone = Arc::new(AtomicBool::new(false));
        let installed = Arc::new(std::sync::atomic::AtomicU8::new(
            ferryx_rd_proto::MicSinkState::NotInstalled as u8,
        ));
        let probe_state = Arc::clone(&installed);
        let hub = Arc::new(MicMixerHub::new(
            Arc::new(|| -> Box<dyn crate::virtual_mic::VirtualMicSink> {
                unreachable!("no guest is active")
            }),
            Arc::new(move || {
                ferryx_rd_proto::MicSinkState::try_from(probe_state.load(Ordering::SeqCst))
                    .expect("sink state")
            }),
        ));

        let mut server = WorkerControlServer::bind(
            "WIN-HOST".into(),
            19730,
            19731,
            1,
            store.clone(),
            Arc::clone(&registry),
            Arc::clone(&allow_input),
            Arc::clone(&allow_clipboard),
            Some(WorkerControlMic {
                allow_microphone: Arc::clone(&allow_microphone),
                hub,
            }),
        )
        .expect("bind control server");
        let endpoint = server.endpoint();
        assert_eq!(endpoint.token.len(), 64);

        let status = WorkerControlClient::status(&endpoint).expect("status");
        assert_eq!(status.host_name, "WIN-HOST");
        assert_eq!(status.tcp_port, 19730);
        assert_eq!(status.udp_port, 19731);
        assert!(status.allow_input && status.allow_clipboard);
        assert!(!status.allow_microphone, "the microphone starts ungranted");
        let mic = status.mic.expect("mic status");
        assert_eq!(mic.sink, ferryx_rd_proto::MicSinkState::NotInstalled as u8);
        assert!(mic.active_guests.is_empty());

        let updated = WorkerControlClient::set_policy(&endpoint, false, true, true, false)
            .expect("set_policy");
        assert!(!updated.allow_input);
        assert!(updated.allow_clipboard);
        assert!(updated.allow_microphone);
        assert!(!allow_input.load(Ordering::SeqCst));
        assert!(allow_clipboard.load(Ordering::SeqCst));
        assert!(allow_microphone.load(Ordering::SeqCst));

        installed.store(ferryx_rd_proto::MicSinkState::Ready as u8, Ordering::SeqCst);
        let refreshed = WorkerControlClient::refresh_mic(&endpoint).expect("refresh_mic");
        assert_eq!(
            refreshed.mic.expect("mic status").sink,
            ferryx_rd_proto::MicSinkState::Ready as u8
        );

        let (guard, commands) = registry.join(
            crate::guests::GuestSession {
                id: "guest".into(),
                pairing_id: "guest".into(),
                name: "guest".into(),
                peer: "127.0.0.1:1".parse().unwrap(),
                trust: PairingTrust::Owner,
                connected_at: std::time::Instant::now(),
            },
            true,
        );
        let owned = WorkerControlClient::status(&endpoint).expect("status");
        assert!(owned.sessions[0].in_control);
        let revoked = WorkerControlClient::revoke_all_control(&endpoint).expect("revoke all");
        assert!(!revoked.sessions[0].in_control);
        assert!(commands
            .try_iter()
            .any(|command| matches!(command, crate::guests::GuestCommand::End(_))));
        drop(guard);

        let first = WorkerControlClient::ensure_pairing(&endpoint, "FERRYX-TEST1", "MacBook Air")
            .expect("pair first");
        let second = WorkerControlClient::ensure_pairing(&endpoint, "FERRYX-TEST1", "Renamed")
            .expect("pair idempotent");
        assert_eq!(first, second);
        assert_eq!(first.tcp_port, 19730);
        assert_eq!(first.udp_port, 19731);
        let stored = store.load("FERRYX-TEST1").expect("load").expect("present");
        assert_eq!(stored.key, first.key);
        let (trust, perms) = store.authorization("FERRYX-TEST1").expect("auth");
        assert_eq!(trust, PairingTrust::Owner);
        assert_eq!(perms, None);

        let (revoked, kicked) =
            WorkerControlClient::revoke_pairing(&endpoint, "FERRYX-TEST1").expect("revoke");
        assert!(revoked);
        assert_eq!(kicked, 0);
        assert!(store
            .load("FERRYX-TEST1")
            .expect("load after revoke")
            .is_none());

        let (answered, _) =
            WorkerControlClient::respond(&endpoint, "missing-req", true).expect("respond");
        assert!(!answered);

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_token_is_rejected_without_mutating_state() {
        let (dir, store) = temp_store("auth");
        let registry = Arc::new(GuestRegistry::with_store(store.clone()));
        let allow_input = Arc::new(AtomicBool::new(true));
        let allow_clipboard = Arc::new(AtomicBool::new(true));

        let mut server = WorkerControlServer::bind(
            "WIN-HOST".into(),
            19730,
            19731,
            1,
            store.clone(),
            registry,
            Arc::clone(&allow_input),
            Arc::clone(&allow_clipboard),
            None,
        )
        .expect("bind");
        let mut wrong = server.endpoint();
        wrong.token = "0".repeat(64);

        let err = WorkerControlClient::set_policy(&wrong, false, false, false, true).unwrap_err();
        assert_eq!(err.code, "UNAUTHORIZED");
        assert!(allow_input.load(Ordering::SeqCst));
        assert!(allow_clipboard.load(Ordering::SeqCst));

        let err =
            WorkerControlClient::ensure_pairing(&wrong, "FERRYX-BAD", "Attacker").unwrap_err();
        assert_eq!(err.code, "UNAUTHORIZED");
        assert!(store.load("FERRYX-BAD").expect("load").is_none());

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_request_is_rejected() {
        let (dir, store) = temp_store("oversized");
        let registry = Arc::new(GuestRegistry::with_store(store.clone()));
        let mut server = WorkerControlServer::bind(
            "WIN-HOST".into(),
            19730,
            19731,
            1,
            store,
            registry,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .expect("bind");
        let ep = server.endpoint();

        let mut raw = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, ep.control_port)))
            .expect("connect");
        let mut big = vec![b'a'; MAX_REQUEST_BYTES + 128];
        big.push(b'\n');
        let _ = raw.write_all(&big);
        let _ = raw.flush();
        let line = read_bounded_line(&raw, MAX_REQUEST_BYTES)
            .expect("read reply")
            .expect("err line");
        let parsed: WireResponse = serde_json::from_str(&line).expect("json");
        assert!(matches!(parsed, WireResponse::Err { code, .. } if code == "BAD_REQUEST"));

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
