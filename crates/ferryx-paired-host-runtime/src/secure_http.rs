//! End-to-end encrypted relay transport for paired hosts.
//!
//! A host paired with its machine attach key is reached through the relay as an opaque
//! session: the client allocates it (`POST /api/v1/attach/session?e2e=1`), dials
//! `/tunnel/opaque/{session}`, runs the existing Noise initiator (`paired_host::attach`),
//! and speaks plain HTTP/1.1 to the machine's loopback gateway inside the encrypted frames.
//! The relay only ever carries ciphertext. A host with a verified direct route may instead be
//! dialled over that loopback origin; the same encrypted handshake runs on either socket, and an
//! unavailable direct route simply loses the race to the relay.
use super::{
    attach::RelayAttachedStream,
    client::ClientError,
    home_route::{self, DialAttempt, DialOrigin, DialedVia},
    inventory::{HostAttach, PublishedOrigin},
    path_select::{AttachPath, CandidatePath},
    relay_mux::{self, MuxKey, MuxLane, OpenChannelOutcome},
    resume_link::{Redial, Routes},
};
use ferryx_remote_core::attach_crypto::{WebSocketByteStream, MAX_ATTACH_PLAINTEXT};
use ferryx_remote_core::home_relay::HomeRelay;
use ferryx_remote_core::relay_mux::{
    mux_resume_enabled, MuxHandshakeError, RelayMuxClient, RelayMuxStream, ResumeDenial,
    ResumeReply,
};
use ferryx_remote_core::relay_protocol::SessionKind;
use std::{
    collections::HashMap,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf},
    net::TcpStream,
};
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, protocol::WebSocketConfig},
    MaybeTlsStream, WebSocketStream,
};

/// Build string every updated Rust client sends on relay requests.
pub const CLIENT_BUILD: &str = concat!("ferryx/", env!("FERRYX_APP_VERSION"));
pub const CLIENT_BUILD_HEADER: &str = "x-ferryx-client-build";
/// Asks a terminal attach to name the pane's holder, and whether it may be taken over, as JSON.
/// A host that predates it answers its plain `CONTROL_CONFLICT`.
const REFUSAL_FORMAT_HEADER: &str = "x-ferryx-refusal-format";

pub fn request_typed_refusal(headers: &mut tungstenite::http::HeaderMap, path: &str) {
    if path.starts_with("/api/v1/terminal/") {
        headers.insert(
            REFUSAL_FORMAT_HEADER,
            tungstenite::http::HeaderValue::from_static("json"),
        );
    }
}
/// Bound on one allocation + tunnel dial + handshake.
pub const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on one `POST /api/v1/attach/session?e2e=1` allocation round trip so a half-open pooled
/// socket cannot burn the caller's entire 30 s establishment budget before failing.
const ALLOCATE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time a synchronous Direct mux promotion (`promote_mux_to_direct`) may spend before
/// letting the caller proceed on the already-live Relay mux.
const DIRECT_PROMOTE_BUDGET: Duration = Duration::from_secs(5);
/// Maximum time a single mux dial attempt may spend inside `shared_request` or
/// `open_secure_websocket_with_path`, leaving room inside `ESTABLISH_TIMEOUT` for the legacy
/// single-stream fallback when a mux dial stalls.
const MUX_ESTABLISH_BUDGET: Duration = Duration::from_secs(15);
/// Maximum time the single fresh mux redial after a dead reused mux may spend, leaving room
/// inside `ESTABLISH_TIMEOUT` for legacy fallback if the redial also fails.
const MUX_REDIAL_BUDGET: Duration = Duration::from_secs(10);
/// Delay with zero response/upgrade bytes before sending an immediate channel-0 Ping probe on the
/// underlying mux. Healthy long-polls answer Pong and keep waiting; half-open muxes die within
/// `RELAY_MUX_REPROBE_GRACE` instead of waiting out `RELAY_MUX_SILENCE_LIMIT`.
const MUX_SILENT_PROBE_DELAY: Duration = Duration::from_secs(4);

/// The deadline of one establishment that starts now. A caller that may establish more than once
/// for one request (the mux, then the legacy tunnel) passes the same deadline to every attempt.
pub fn establish_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + ESTABLISH_TIMEOUT
}

fn is_terminal_mux_error(code: &str) -> bool {
    matches!(
        code,
        "RATE_LIMITED"
            | "UNAUTHORIZED"
            | "PERMISSION_DENIED"
            | "E2E_UNSUPPORTED"
            | "REPAIR_REQUIRED"
            | "PAIRED_HOST_WRONG_MACHINE"
            | "REMOTE_SUSPENDED"
            | "CAPACITY_EXCEEDED"
    )
}
/// Bound on a response status line plus headers.
const MAX_RESPONSE_HEAD: usize = 64 * 1024;
/// Bound on an allocation answer.
const MAX_ALLOCATION_BODY: usize = 64 * 1024;
/// How long allocations to a relay stay paused after it answers 429 without `Retry-After`.
const RATE_LIMIT_DEFAULT_COOLDOWN: Duration = Duration::from_secs(10);
/// Upper bound on a relay-requested pause, so a bad header cannot park a relay for long.
const RATE_LIMIT_MAX_COOLDOWN: Duration = Duration::from_secs(60);

/// Per relay origin: allocations are refused locally until this instant. The relay's admission
/// limit is per source IP, so every request sent while it is limited only extends the outage
/// for every machine behind the same address, remote desktop included.
static RATE_LIMITED_UNTIL: LazyLock<Mutex<HashMap<String, std::time::Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn rate_limit_active(origin: &str, now: std::time::Instant) -> bool {
    let mut until = RATE_LIMITED_UNTIL.lock().unwrap_or_else(|p| p.into_inner());
    match until.get(origin) {
        Some(deadline) if now < *deadline => true,
        Some(_) => {
            until.remove(origin);
            false
        }
        None => false,
    }
}

/// How long requests to `origin` stay refused by the 429 gate from now, `None` when it is open.
pub fn rate_limit_remaining(origin: &str) -> Option<Duration> {
    let now = std::time::Instant::now();
    RATE_LIMITED_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(origin.trim_end_matches('/'))
        .map(|deadline| deadline.saturating_duration_since(now))
        .filter(|remaining| !remaining.is_zero())
}

pub(super) fn record_rate_limit(origin: &str, retry_after: Option<&str>, now: std::time::Instant) {
    let pause = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(RATE_LIMIT_DEFAULT_COOLDOWN, Duration::from_secs)
        .clamp(Duration::from_secs(1), RATE_LIMIT_MAX_COOLDOWN);
    RATE_LIMITED_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(origin.to_owned(), now + pause);
}

/// First pause after the relay reports a machine offline, and the ceiling the doubling stops at.
const MACHINE_OFFLINE_INITIAL_PAUSE: Duration = Duration::from_secs(5);
const MACHINE_OFFLINE_MAX_PAUSE: Duration = Duration::from_secs(60);

/// (relay origin, machine) -> (refused until, the pause that produced it).
type MachineOfflineGate = HashMap<(String, String), (std::time::Instant, Duration)>;

/// Per (relay origin, machine): allocations are refused locally until this instant, together
/// with the pause that produced it. An offline machine (asleep, powered off, no control
/// channel) keeps answering 409 however often it is asked, so each consecutive refusal doubles
/// the pause and the machine is not dialled again until it expires.
static MACHINE_OFFLINE_UNTIL: LazyLock<Mutex<MachineOfflineGate>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Next pause for a machine and whether this refusal starts a new streak.
fn offline_gate_update(prev: Option<Duration>) -> (Duration, bool) {
    match prev {
        None => (MACHINE_OFFLINE_INITIAL_PAUSE, true),
        // The entry survives its own expiry on purpose: a refusal is only ever observed after
        // the previous pause ran out, so it has to double from the recorded streak, not restart.
        // `record_machine_offline` drops an entry that ended long enough ago to be a new outage.
        Some(pause) => ((pause * 2).min(MACHINE_OFFLINE_MAX_PAUSE), false),
    }
}

fn offline_gate_key(origin: &str, machine_id: &str) -> (String, String) {
    (origin.to_owned(), machine_id.to_owned())
}

fn offline_gate_active(origin: &str, machine_id: &str, now: std::time::Instant) -> bool {
    let gates = MACHINE_OFFLINE_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    gates
        .get(&offline_gate_key(origin, machine_id))
        .is_some_and(|(until, _)| now < *until)
}

/// Records one offline refusal; answers the pause applied and whether it opened the streak.
fn record_machine_offline(
    origin: &str,
    machine_id: &str,
    now: std::time::Instant,
) -> (Duration, bool) {
    let key = offline_gate_key(origin, machine_id);
    let mut gates = MACHINE_OFFLINE_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // A streak only continues while refusals keep arriving: one whose pause ended more than the
    // ceiling ago belongs to a new outage (no allocation was even attempted in between, so no
    // success could clear it), which restarts at the initial pause and earns its own WARN.
    let prev = gates
        .get(&key)
        .filter(|(until, _)| now.saturating_duration_since(*until) <= MACHINE_OFFLINE_MAX_PAUSE)
        .map(|(_, pause)| *pause);
    let (pause, first) = offline_gate_update(prev);
    gates.insert(key, (now + pause, pause));
    (pause, first)
}

fn clear_machine_offline(origin: &str, machine_id: &str) {
    MACHINE_OFFLINE_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&offline_gate_key(origin, machine_id));
}

/// Ends any active dialing pause for `machine_id` without dropping its offline streak, so the next
/// dial reaches the relay while another refusal still lengthens the pause without a new WARN.
pub fn forget_offline_pause(machine_id: &str) {
    let now = std::time::Instant::now();
    let mut gates = MACHINE_OFFLINE_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    for ((_, machine), (until, _)) in gates.iter_mut() {
        if machine == machine_id && *until > now {
            *until = now;
        }
    }
}

/// The state a long absent machine leaves behind: no open connection to it, and a pause on
/// dialing it.
#[cfg(any(test, feature = "test-support"))]
pub fn pause_machine_for_test(origin: &str, host_id: &str, machine_id: &str, pause: Duration) {
    evict_sessions(host_id, None);
    relay_mux::evict_host(host_id);
    MACHINE_OFFLINE_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(
            offline_gate_key(origin.trim_end_matches('/'), machine_id),
            (std::time::Instant::now() + pause, pause),
        );
}

/// The byte stream under a paired-host WebSocket: a network socket (direct or legacy
/// relay, TLS is layered by `MaybeTlsStream`) or the plaintext end of an encrypted tunnel.
pub enum PairedStream {
    Net(TcpStream),
    Tunnel(DuplexStream),
    Mux(RelayMuxStream),
}
/// Every paired-host WebSocket, whichever path carries it.
pub type PairedSocket = WebSocketStream<MaybeTlsStream<PairedStream>>;

impl AsyncRead for PairedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Net(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tunnel(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Mux(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for PairedStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Net(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tunnel(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Mux(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Net(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tunnel(stream) => Pin::new(stream).poll_flush(cx),
            Self::Mux(stream) => Pin::new(stream).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Net(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tunnel(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Mux(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// The most refusal body an upgrade reads; every typed refusal is far smaller.
const MAX_REFUSAL_BODY: u64 = 16 * 1024;

/// Lends a stream to the WebSocket handshake and keeps a copy of what the handshake read.
struct HandshakeTap<'a, S> {
    stream: &'a mut S,
    read: &'a mut Vec<u8>,
}

impl<S: AsyncRead + Unpin> AsyncRead for HandshakeTap<'_, S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut *this.stream).poll_read(cx, buf);
        this.read.extend_from_slice(&buf.filled()[before..]);
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HandshakeTap<'_, S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.get_mut().stream).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Upgrades `stream` to a WebSocket. tungstenite drops the stream as soon as a refusal's headers
/// are in, with only the body bytes that came in the same read; this finishes the body its
/// `Content-Length` announces, so a refusal keeps its code and details however the network splits
/// it. The caller's deadline bounds the wait, and a connection that ends early yields what arrived.
async fn upgrade_websocket<S: AsyncRead + AsyncWrite + Unpin>(
    request: tungstenite::handshake::client::Request,
    mut stream: S,
    config: WebSocketConfig,
) -> Result<(WebSocketStream<S>, tungstenite::handshake::client::Response), tungstenite::Error> {
    use tokio::io::AsyncReadExt;
    use tungstenite::{
        error::ProtocolError,
        handshake::{client::Response, machine::TryParse},
        protocol::Role,
    };
    let mut read = Vec::new();
    let tap = HandshakeTap {
        stream: &mut stream,
        read: &mut read,
    };
    let upgraded = tokio_tungstenite::client_async_with_config(request, tap, Some(config))
        .await
        .map(|(_, response)| response);
    match upgraded {
        Ok(response) => {
            // Frames sent right behind the 101 were read with it and belong to the socket.
            let (head, _) = Response::try_parse(&read)?.ok_or(tungstenite::Error::Protocol(
                ProtocolError::HandshakeIncomplete,
            ))?;
            let frames = read.split_off(head);
            let socket =
                WebSocketStream::from_partially_read(stream, frames, Role::Client, Some(config))
                    .await;
            Ok((socket, response))
        }
        Err(tungstenite::Error::Http(mut refusal)) => {
            let announced = refusal
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .unwrap_or(0)
                .min(MAX_REFUSAL_BODY);
            let body = refusal.body_mut().get_or_insert_default();
            let missing = announced.saturating_sub(body.len() as u64);
            if let Err(error) = (&mut stream).take(missing).read_to_end(body).await {
                tracing::warn!(%error, "paired host upgrade refusal ended early");
            }
            Err(tungstenite::Error::Http(refusal))
        }
        Err(error) => Err(error),
    }
}

/// Dials a `ws`/`wss` URL over TCP the way `connect_async_with_config(.., true)` does
/// (Nagle off, default rustls roots for `wss`), yielding the shared socket type.
pub async fn connect_net_websocket(
    request: tungstenite::handshake::client::Request,
    config: WebSocketConfig,
) -> Result<PairedSocket, tungstenite::Error> {
    connect_net_websocket_with_response(request, config)
        .await
        .map(|(socket, _)| socket)
}

/// [`connect_net_websocket`], also returning the HTTP 101 response so callers can read the
/// headers the server negotiated on the upgrade.
pub async fn connect_net_websocket_with_response(
    request: tungstenite::handshake::client::Request,
    config: WebSocketConfig,
) -> Result<(PairedSocket, tungstenite::handshake::client::Response), tungstenite::Error> {
    use tungstenite::error::UrlError;
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(tungstenite::Error::Url(UrlError::NoHostName))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .or(match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(tungstenite::Error::Url(UrlError::UnsupportedUrlScheme))?;
    let tcp = TcpStream::connect((host.as_str(), port)).await?;
    ferryx_remote_core::tcp_keepalive::configure_relay_tcp(&tcp);
    if request.uri().scheme_str() == Some("ws") {
        let stream = MaybeTlsStream::Plain(PairedStream::Net(tcp));
        return upgrade_websocket(request, stream, config).await;
    }
    tokio_tungstenite::client_async_tls_with_config(
        request,
        PairedStream::Net(tcp),
        Some(config),
        None,
    )
    .await
}

/// The directory holding this client's own attach identity. Deliberately separate from
/// the machine's `attach-identity.json`: a client key must never be the machine key.
pub fn client_attach_dir() -> Result<PathBuf, ClientError> {
    let unavailable = || ClientError::local("ATTACH_IDENTITY_UNAVAILABLE");
    let dir = ferryx_remote_core::auth::canonical_identity_dir()
        .map_err(|_| unavailable())?
        .join("paired-host-client");
    std::fs::create_dir_all(&dir).map_err(|_| unavailable())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| unavailable())?;
    }
    Ok(dir)
}

/// This client's attach public key (base64), generating the identity on first use.
/// The private half never leaves this process's disk store.
pub fn client_attach_public_key() -> Result<String, ClientError> {
    ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(&client_attach_dir()?)
        .map(|identity| identity.public_key)
        .map_err(|_| ClientError::local("ATTACH_IDENTITY_UNAVAILABLE"))
}

fn session_id_valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Maps a refused allocation to a typed code. Never carries relay prose.
fn allocation_error(status: u16, body: &[u8]) -> ClientError {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok();
    let code = value.as_ref().and_then(|v| {
        v.get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| v.pointer("/error/code").and_then(serde_json::Value::as_str))
    });
    if code == Some("E2E_REQUIRED") || status == 426 {
        return ClientError::local("REPAIR_REQUIRED");
    }
    ClientError::local(match (status, code) {
        // An account relay that only accepts account sessions answers the device token
        // with a bare or generic 401; a relay that knows `?e2e=1` names a specific code.
        // `E2E_UNSUPPORTED` is a hard error: there is no plaintext relay route to fall back to.
        (401, None) | (401, Some("UNAUTHORIZED")) => "E2E_UNSUPPORTED",
        (401, _) => "UNAUTHORIZED",
        (409, _) | (502, _) | (503, _) => "HOST_UNAVAILABLE",
        (402, _) => "REMOTE_SUSPENDED",
        (404, Some("MACHINE_NOT_FOUND")) => "PAIRED_HOST_WRONG_MACHINE",
        // A relay that predates `?e2e=1` device-token allocation.
        (404, _) | (405, _) | (400, _) => "E2E_UNSUPPORTED",
        (429, _) => "RATE_LIMITED",
        (504, _) => "TIMEOUT",
        _ => "PAIRED_HOST_REMOTE_ERROR",
    })
}

/// `POST {dial.origin}/api/v1/attach/session?e2e=1`; answers the opaque session id, which only
/// that origin knows. A non-default `kind` is declared so the relay applies that kind's session
/// lifetime. What the canonical relay or a refusing home node says about the home of `host_id` is
/// kept for the next dial.
async fn allocate_e2e_session(
    http: &reqwest::Client,
    dial: &DialOrigin,
    host_id: Option<&str>,
    bearer: &str,
    machine_id: &str,
    kind: SessionKind,
    deadline: tokio::time::Instant,
) -> Result<String, ClientError> {
    let origin = dial.origin.trim_end_matches('/');
    // A machine the relay just reported offline is not asked again until its pause expires:
    // callers already treat HOST_UNAVAILABLE as "try later" for the 409 this replaces.
    if !rate_limit_active(origin, std::time::Instant::now())
        && offline_gate_active(origin, machine_id, std::time::Instant::now())
    {
        return Err(ClientError::local("HOST_UNAVAILABLE"));
    }
    allocate_past_offline_pause(http, dial, host_id, bearer, machine_id, kind, deadline).await
}

async fn allocate_for_dial(
    past_offline_pause: bool,
    http: &reqwest::Client,
    dial: &DialOrigin,
    host_id: Option<&str>,
    bearer: &str,
    machine_id: &str,
    kind: SessionKind,
    deadline: tokio::time::Instant,
) -> Result<String, ClientError> {
    if past_offline_pause {
        allocate_past_offline_pause(http, dial, host_id, bearer, machine_id, kind, deadline).await
    } else {
        allocate_e2e_session(http, dial, host_id, bearer, machine_id, kind, deadline).await
    }
}

/// [`allocate_e2e_session`] for a mux replacement dial: the offline pause does not hold it back,
/// because the machine dropping its connection is what that dial recovers from. The 429 gate
/// still does.
async fn allocate_past_offline_pause(
    http: &reqwest::Client,
    dial: &DialOrigin,
    host_id: Option<&str>,
    bearer: &str,
    machine_id: &str,
    kind: SessionKind,
    deadline: tokio::time::Instant,
) -> Result<String, ClientError> {
    let origin = dial.origin.trim_end_matches('/');
    if rate_limit_active(origin, std::time::Instant::now()) {
        return Err(ClientError::local("RATE_LIMITED"));
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(ClientError::local("TIMEOUT"));
    }
    let request_timeout = remaining.min(ALLOCATE_TIMEOUT);
    let request = if kind == SessionKind::default() {
        serde_json::json!({ "machineId": machine_id })
    } else {
        serde_json::json!({ "machineId": machine_id, "sessionKind": kind })
    };
    let body = serde_json::to_vec(&request).map_err(|_| ClientError::local("INVALID_REQUEST"))?;
    let mut response = http
        .post(format!("{origin}/api/v1/attach/session?e2e=1"))
        .bearer_auth(bearer)
        .header("content-type", "application/json")
        .header(CLIENT_BUILD_HEADER, CLIENT_BUILD)
        .timeout(request_timeout)
        .body(body)
        .send()
        .await
        .map_err(|error| {
            ClientError::local(if error.is_timeout() {
                "TIMEOUT"
            } else {
                "HOST_UNAVAILABLE"
            })
        })?;
    let status = response.status();
    super::client::RELAY_ANSWERED.send_modify(|answers| *answers += 1);
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok());
        record_rate_limit(origin, retry_after, std::time::Instant::now());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        ClientError::local(if error.is_timeout() {
            "TIMEOUT"
        } else {
            "HOST_UNAVAILABLE"
        })
    })? {
        if bytes.len() + chunk.len() > MAX_ALLOCATION_BODY {
            return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        // The typed code collapses 409/502/503 into HOST_UNAVAILABLE, which is right for
        // callers but erases which one happened. The relay's own status and code are the
        // only place that distinction exists, so record them here before mapping.
        let relay_code = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| {
                        value
                            .pointer("/error/code")
                            .and_then(serde_json::Value::as_str)
                    })
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "-".to_owned());
        let now = std::time::Instant::now();
        // A dial that passes the pause is refused like any other: only the first refusal after a
        // pause starts the next, longer one.
        if relay_code == "MACHINE_OFFLINE" && !offline_gate_active(origin, machine_id, now) {
            // One WARN per offline streak: an asleep machine would otherwise warn on every
            // retry for as long as it stays asleep.
            let (pause, first) = record_machine_offline(origin, machine_id, now);
            if first {
                tracing::warn!(
                    machine_id = %machine_id,
                    kind = ?kind,
                    http_status = status.as_u16(),
                    relay_code = %relay_code,
                    offline_pause_secs = pause.as_secs(),
                    "relay refused the egress session allocation"
                );
            } else {
                tracing::debug!(
                    machine_id = %machine_id,
                    kind = ?kind,
                    http_status = status.as_u16(),
                    relay_code = %relay_code,
                    offline_pause_secs = pause.as_secs(),
                    "relay refused the egress session allocation"
                );
            }
        } else if relay_code != "MACHINE_OFFLINE" {
            tracing::warn!(
                machine_id = %machine_id,
                kind = ?kind,
                http_status = status.as_u16(),
                relay_code = %relay_code,
                "relay refused the egress session allocation"
            );
        }
        if let (Some(host_id), Some(_)) = (host_id, &dial.home) {
            home_route::refused(host_id, &bytes).await;
        }
        return Err(allocation_error(status.as_u16(), &bytes));
    }
    // The relay answered the allocation, so the offline streak for this machine is over.
    clear_machine_offline(origin, machine_id);
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Allocated {
        session_id: String,
        machine_id: String,
        #[serde(default)]
        opaque: bool,
        #[serde(flatten)]
        home: Option<HomeRelay>,
    }
    let allocated: Allocated = serde_json::from_slice(&bytes)
        .map_err(|_| ClientError::local("PAIRED_HOST_INVALID_RESPONSE"))?;
    // A non-opaque session would be proxied by the relay in plaintext: refuse it.
    if !allocated.opaque
        || allocated.machine_id != machine_id
        || !session_id_valid(&allocated.session_id)
    {
        return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
    }
    if let (Some(host_id), None) = (host_id, &dial.home) {
        home_route::learn(host_id, allocated.home).await;
    }
    Ok(allocated.session_id)
}

/// One complete HTTP/1.1 response read from the tunnel. Header names are lowercased.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Parses one response from the front of `buf`. `Ok(None)` means more bytes are needed;
/// `Ok(Some((response, consumed)))` reports how many bytes the response used. A body over
/// `limit` is refused as soon as it is known, before it is buffered.
pub fn parse_response(
    buf: &[u8],
    limit: usize,
) -> Result<Option<(HttpResponse, usize)>, ClientError> {
    let invalid = || ClientError::local("PAIRED_HOST_INVALID_RESPONSE");
    let Some(head_end) = find(buf, b"\r\n\r\n") else {
        if buf.len() > MAX_RESPONSE_HEAD {
            return Err(invalid());
        }
        return Ok(None);
    };
    if head_end > MAX_RESPONSE_HEAD {
        return Err(invalid());
    }
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| invalid())?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(invalid)?;
    let mut parts = status_line.splitn(3, ' ');
    if !parts
        .next()
        .is_some_and(|version| version.starts_with("HTTP/1."))
    {
        return Err(invalid());
    }
    let status: u16 = parts
        .next()
        .filter(|code| code.len() == 3)
        .and_then(|code| code.parse().ok())
        .ok_or_else(invalid)?;
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(invalid)?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let body_start = head_end + 4;
    let rest = &buf[body_start..];
    let response = |body: Vec<u8>| HttpResponse {
        status,
        headers: headers.clone(),
        body,
    };
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return Ok(Some((response(Vec::new()), body_start)));
    }
    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        let mut body = Vec::new();
        let mut at = 0usize;
        loop {
            let Some(line_end) = find(&rest[at..], b"\r\n") else {
                return Ok(None);
            };
            let line = std::str::from_utf8(&rest[at..at + line_end]).map_err(|_| invalid())?;
            let size_text = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).map_err(|_| invalid())?;
            at += line_end + 2;
            if size == 0 {
                // Trailers (normally none) end with an empty line.
                let Some(trailer_end) = find(&rest[at..], b"\r\n") else {
                    return Ok(None);
                };
                if trailer_end == 0 {
                    return Ok(Some((response(body), body_start + at + 2)));
                }
                let Some(end) = find(&rest[at..], b"\r\n\r\n") else {
                    return Ok(None);
                };
                return Ok(Some((response(body), body_start + at + end + 4)));
            }
            if body.len().saturating_add(size) > limit {
                return Err(ClientError::local("PAYLOAD_TOO_LARGE"));
            }
            if rest.len() < at + size + 2 {
                return Ok(None);
            }
            if &rest[at + size..at + size + 2] != b"\r\n" {
                return Err(invalid());
            }
            body.extend_from_slice(&rest[at..at + size]);
            at += size + 2;
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map(|(_, value)| value.parse::<usize>().map_err(|_| invalid()))
        .transpose()?
        // A kept-alive tunnel cannot delimit a body that names no length.
        .ok_or_else(invalid)?;
    if length > limit {
        return Err(ClientError::local("PAYLOAD_TOO_LARGE"));
    }
    if rest.len() < length {
        return Ok(None);
    }
    Ok(Some((
        response(rest[..length].to_vec()),
        body_start + length,
    )))
}

/// Encodes one HTTP/1.1 request for the machine's loopback gateway.
fn encode_request(
    method: &str,
    path_and_query: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> Result<Vec<u8>, ClientError> {
    let invalid = || ClientError::local("INVALID_REQUEST");
    let clean = |text: &str| !text.bytes().any(|b| b.is_ascii_control() || b == b' ');
    if !path_and_query.starts_with('/') || !clean(path_and_query) || !clean(method) {
        return Err(invalid());
    }
    let body = body.unwrap_or_default();
    let mut out = format!("{method} {path_and_query} HTTP/1.1\r\nHost: localhost\r\n");
    for (name, value) in headers {
        if !clean(name) || value.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err(invalid());
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    Ok(bytes)
}

/// An HTTP/1.1 conversation with the machine's loopback gateway inside one opaque session.
pub struct SecureHttpSession {
    stream: RelayAttachedStream,
    via: DialedVia,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateScope {
    All,
    NonRelayOnly,
    DirectOnly,
    RelayOnly,
}

/// The candidate paths for one attach attempt: a verified direct route for `host_id`, plus the
/// relay. The direct candidate carries the machine id we already know this host to be, so a
/// stale route to a different machine cannot complete the attach.
#[cfg(test)]
fn attach_candidates(
    host_id: Option<&str>,
    relay_origin: &str,
    machine_id: &str,
    bearer: &str,
    published_origins: &[PublishedOrigin],
) -> Vec<CandidatePath> {
    attach_candidates_for_scope(
        host_id,
        relay_origin,
        machine_id,
        bearer,
        published_origins,
        CandidateScope::All,
    )
}

fn attach_candidates_for_scope(
    host_id: Option<&str>,
    relay_origin: &str,
    machine_id: &str,
    bearer: &str,
    published_origins: &[PublishedOrigin],
    scope: CandidateScope,
) -> Vec<CandidatePath> {
    // Two independent sources of a direct route, both kept: the verified direct route this client
    // discovered for the host (which carries the auth token the machine's gateway wants), and the
    // origins the host itself published (which carry no token). An empty set from either simply
    // contributes nothing, so a host that publishes nothing keeps today's behaviour exactly.
    let mut candidates = Vec::with_capacity(3);
    let published =
        super::path_select::candidates_for_published(published_origins, relay_origin, machine_id);
    // Grant redemption has no host record yet (the pairing exchange is what creates one), so it
    // runs relay-only. Everything attached to a known host races its verified direct route.
    if let Some(host_id) = host_id.filter(|_| scope != CandidateScope::RelayOnly) {
        if let Some(direct) = super::path_select::direct_candidate(
            &super::direct_route::GLOBAL_DIRECT_ROUTES,
            host_id,
            Some(bearer.to_string()),
            Some(machine_id.to_string()),
        ) {
            candidates.push(direct);
        }
    }
    if !matches!(
        scope,
        CandidateScope::DirectOnly | CandidateScope::RelayOnly
    ) {
        candidates.extend(
            published
                .into_iter()
                .filter(|candidate| candidate.path != AttachPath::Relay),
        );
    }
    if matches!(scope, CandidateScope::All | CandidateScope::RelayOnly) {
        // The relay is appended exactly once, with the bearer: it is the guaranteed last resort.
        candidates.push(CandidatePath::with_expected_machine_id(
            AttachPath::Relay,
            relay_origin.to_string(),
            Some(bearer.to_string()),
            Some(machine_id.to_string()),
        ));
    }
    candidates
}

enum DirectDialError {
    /// Underlying TCP/WS transport could not be reached (connection refused, reset, EOF).
    Transport(String),
    /// Peer answered with an HTTP refusal or Noise handshake rejection — not a lost QUIC route.
    Rejected(String),
}

impl DirectDialError {
    fn into_message(self) -> String {
        match self {
            Self::Transport(msg) | Self::Rejected(msg) => msg,
        }
    }
}

/// Dials `origin`'s `/api/v1/attach` and completes the Noise IK handshake against the machine's
/// static key, bound to `machine_id` and the direct session id. The error names the failed step.
async fn dial_direct_attach(
    origin: &str,
    identity: &ferryx_foundation::attach_identity::AttachIdentity,
    machine_attach_public_key: &str,
    machine_id: &str,
    enrollment_epoch: &str,
) -> Result<RelayAttachedStream, DirectDialError> {
    let ws_base = origin
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let url = format!("{}/api/v1/attach", ws_base.trim_end_matches('/'));
    let (ws, _, _) = ferryx_remote_core::tcp_keepalive::connect_relay_websocket(url, None)
        .await
        .map_err(|error| match error {
            tungstenite::Error::Http(_) => {
                DirectDialError::Rejected(format!("direct dial refused: {error}"))
            }
            other => DirectDialError::Transport(format!("direct dial failed: {other}")),
        })?;
    super::attach::attach_handshake(
        ws,
        identity,
        machine_attach_public_key,
        machine_id,
        super::attach::DIRECT_ATTACH_SESSION_ID,
        enrollment_epoch,
    )
    .await
    .map_err(|error| DirectDialError::Rejected(format!("direct attach handshake failed: {error}")))
}

struct StreamTarget<'a> {
    attach: &'a HostAttach,
    kind: SessionKind,
    display_label: &'a str,
    ssh_host_id: Option<&'a str>,
    /// When this establishment gives up (see [`establish_deadline`]).
    deadline: tokio::time::Instant,
    scope: CandidateScope,
    /// Set for a mux replacement dial (see [`allocate_past_offline_pause`]).
    past_offline_pause: bool,
}

async fn establish_stream(
    http: &reqwest::Client,
    host_id: Option<&str>,
    relay_origin: &str,
    allocation_bearer: &str,
    machine_id: &str,
    target: StreamTarget<'_>,
    published_origins: &[PublishedOrigin],
) -> Result<SecureHttpSession, ClientError> {
    establish_stream_with_path(
        http,
        host_id,
        relay_origin,
        allocation_bearer,
        machine_id,
        target,
        published_origins,
    )
    .await
    .map(|(stream, via)| SecureHttpSession { stream, via })
}

/// Records why one attach candidate lost the race. The race used to answer `()`, so a
/// bare `HOST_UNAVAILABLE` at the end named neither the route that failed nor the reason.
fn record_candidate_failure(
    sink: &Mutex<Vec<(AttachPath, String)>>,
    path: AttachPath,
    cause: impl std::fmt::Display,
) {
    sink.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .push((path, cause.to_string()));
}

/// The machine-side detail when a client error carries one; the code alone otherwise.
fn describe_client_error(error: &ClientError) -> String {
    match error.machine_error.as_deref() {
        Some(machine) => format!("{} ({})", error.code, machine.message),
        None => error.code.clone(),
    }
}

/// Every candidate's failure, rendered for one log line.
fn describe_candidate_failures(sink: &Mutex<Vec<(AttachPath, String)>>) -> String {
    let failures = sink.lock().unwrap_or_else(|poison| poison.into_inner());
    if failures.is_empty() {
        return "no candidate reported a cause".to_owned();
    }
    failures
        .iter()
        .map(|(path, cause)| format!("{path:?}: {cause}"))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Opens the relay leg of an attach at the host's home node, and once more at the canonical relay
/// when the home did not serve the machine. Neither attempt carries a byte of the request yet, so
/// the second one repeats nothing. `overtaken` is set when another path wins the attach race.
/// Answers the home the leg ends at.
async fn over_relay<T, Fut>(
    host_id: Option<&str>,
    relay_origin: &str,
    overtaken: Option<Arc<AtomicBool>>,
    open: impl Fn(DialOrigin) -> Fut,
) -> Result<(T, Option<HomeRelay>), ClientError>
where
    Fut: std::future::Future<Output = Result<T, ClientError>>,
{
    let dial = home_route::dial_origin(host_id, relay_origin);
    let Some(host_id) = host_id else {
        return open(dial).await.map(|leg| (leg, None));
    };
    let attempt = DialAttempt::start(host_id, dial.home.clone(), overtaken);
    let Some(home) = dial.home.clone() else {
        let leg = open(dial).await;
        if !matches!(&leg, Err(error) if home_route::canonical_failed(&error.code)) {
            attempt.served();
        }
        return leg.map(|leg| (leg, None));
    };
    let error = match tokio::time::timeout(home_route::HOME_DIAL_BUDGET, open(dial)).await {
        Ok(Ok(leg)) => {
            attempt.served();
            return Ok((leg, Some(home)));
        }
        Ok(Err(error)) => error,
        Err(_) => ClientError::local("TIMEOUT"),
    };
    if !home_route::home_failed(&error.code) {
        attempt.served();
        return Err(error);
    }
    // Dropping an attempt that was not served pauses the home.
    drop(attempt);
    open(DialOrigin::canonical(relay_origin))
        .await
        .map(|leg| (leg, None))
}

async fn establish_stream_with_path(
    http: &reqwest::Client,
    host_id: Option<&str>,
    relay_origin: &str,
    allocation_bearer: &str,
    machine_id: &str,
    target: StreamTarget<'_>,
    published_origins: &[PublishedOrigin],
) -> Result<(RelayAttachedStream, DialedVia), ClientError> {
    let StreamTarget {
        attach,
        kind,
        display_label,
        ssh_host_id,
        deadline,
        scope,
        past_offline_pause,
    } = target;
    // A caller whose budget is already spent (a mux attempt that timed out before this legacy
    // fallback) gets TIMEOUT now instead of a fresh dial it cannot wait for.
    if tokio::time::Instant::now() >= deadline {
        return Err(ClientError::local("TIMEOUT"));
    }
    let relay_origin = DialOrigin::canonical(relay_origin).origin;
    let dir = client_attach_dir()?;
    tokio::time::timeout_at(deadline, async {
        let mut candidates = attach_candidates_for_scope(
            host_id,
            &relay_origin,
            machine_id,
            allocation_bearer,
            published_origins,
            scope,
        );
        if host_id.is_some()
            && !matches!(
                scope,
                CandidateScope::DirectOnly | CandidateScope::RelayOnly
            )
        {
            let ssh_candidates = super::ssh_forward::candidates_for_paired(
                machine_id,
                ssh_host_id,
                display_label,
                published_origins,
                allocation_bearer,
            )
            .await;
            if !ssh_candidates.is_empty() {
                let insert_at = candidates
                    .iter()
                    .position(|c| c.path == AttachPath::Relay)
                    .unwrap_or(candidates.len());
                candidates.splice(insert_at..insert_at, ssh_candidates);
            }
        }
        let has_non_relay = candidates.iter().any(|c| c.path != AttachPath::Relay);
        if !has_non_relay {
            if !matches!(scope, CandidateScope::All | CandidateScope::RelayOnly) {
                return Err(ClientError::local("HOST_UNAVAILABLE"));
            }
            let dir = &dir;
            let leg = over_relay(host_id, &relay_origin, None, |dial| async move {
                let session_id = allocate_for_dial(
                    past_offline_pause,
                    http,
                    &dial,
                    host_id,
                    allocation_bearer,
                    machine_id,
                    kind,
                    deadline,
                )
                .await?;
                let attached = super::attach::attach_relay_session(
                    &dial.origin,
                    &session_id,
                    machine_id,
                    &attach.machine_attach_public_key,
                    &attach.enrollment_epoch,
                    dir,
                )
                .await;
                super::path_select::release_attach_origin(&session_id);
                attached.map_err(|error| {
                    tracing::warn!("paired host e2e attach failed: {error}");
                    ClientError::local("HOST_UNAVAILABLE")
                })
            });
            let (stream, home) = Box::pin(leg).await?;
            if let Some(host_id) = host_id.filter(|_| scope == CandidateScope::All) {
                super::direct_route::GLOBAL_DIRECT_ROUTES
                    .record_active_transport(host_id, AttachPath::Relay);
            }
            let via = DialedVia {
                home,
                ..AttachPath::Relay.into()
            };
            return Ok((stream, via));
        }

        for candidate in &mut candidates {
            if candidate.path == AttachPath::Relay {
                candidate.probe_budget =
                    Some(deadline.saturating_duration_since(tokio::time::Instant::now()));
            }
        }
        let identity = Arc::new(
            ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(&dir)
                .map_err(|_| ClientError::local("INTERNAL_ERROR"))?,
        );
        let relay_error: Arc<Mutex<Option<ClientError>>> = Arc::new(Mutex::new(None));
        let candidate_failures: Arc<Mutex<Vec<(AttachPath, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let candidate_failures_bg = Arc::clone(&candidate_failures);
        let http_clone = http.clone();
        let bearer_arc = Arc::new(allocation_bearer.to_owned());
        let machine_arc = Arc::new(machine_id.to_owned());
        let pub_key_arc = Arc::new(attach.machine_attach_public_key.clone());
        let epoch_arc = Arc::new(attach.enrollment_epoch.clone());
        let relay_origin_arc = Arc::new(relay_origin.clone());
        let host_id_arc = Arc::new(host_id.map(str::to_owned));
        let relay_error_bg = Arc::clone(&relay_error);
        let direct_attached = Arc::new(AtomicBool::new(false));

        let selected = super::path_select::select_and_reuse_channel(
            &candidates,
            super::path_select::PATH_PROBE_DEADLINE,
            move |candidate| {
                let identity = Arc::clone(&identity);
                let http = http_clone.clone();
                let bearer = Arc::clone(&bearer_arc);
                let machine_id = Arc::clone(&machine_arc);
                let pub_key = Arc::clone(&pub_key_arc);
                let epoch = Arc::clone(&epoch_arc);
                let relay_origin = Arc::clone(&relay_origin_arc);
                let host_id = Arc::clone(&host_id_arc);
                let relay_error = Arc::clone(&relay_error_bg);
                let direct_attached = Arc::clone(&direct_attached);
                let failures = Arc::clone(&candidate_failures_bg);
                let path = candidate.path;
                async move {
                    if let Some(expected) = candidate.expected_machine_id.as_deref() {
                        if expected != machine_id.as_str() {
                            record_candidate_failure(
                                failures.as_ref(),
                                path,
                                format!("route is for machine {expected}, host is {machine_id}"),
                            );
                            return Err(());
                        }
                    }
                    let start = std::time::Instant::now();
                    if candidate.path == AttachPath::Relay {
                        let host_id = host_id.as_deref();
                        let (http, bearer, machine_id) = (&http, &bearer, &machine_id);
                        let (identity, pub_key, epoch) = (&identity, &pub_key, &epoch);
                        let failures = failures.as_ref();
                        let overtaken = Some(direct_attached);
                        let leg =
                            over_relay(host_id, &relay_origin, overtaken, |dial| async move {
                                let session_id = allocate_for_dial(
                                    past_offline_pause,
                                    http,
                                    &dial,
                                    host_id,
                                    bearer,
                                    machine_id,
                                    kind,
                                    deadline,
                                )
                                .await
                                .inspect_err(|error| {
                                    record_candidate_failure(failures, path, &error.code);
                                })?;
                                let ws_base = dial
                                    .origin
                                    .replacen("https://", "wss://", 1)
                                    .replacen("http://", "ws://", 1);
                                let url = format!(
                                    "{}/tunnel/opaque/{session_id}",
                                    ws_base.trim_end_matches('/')
                                );
                                let unavailable = |cause: String| {
                                    record_candidate_failure(failures, path, cause);
                                    ClientError::local("HOST_UNAVAILABLE")
                                };
                                let (ws, _, _) =
                                    ferryx_remote_core::tcp_keepalive::connect_relay_websocket(
                                        url, None,
                                    )
                                    .await
                                    .map_err(|error| {
                                        unavailable(format!("relay tunnel dial failed: {error}"))
                                    })?;
                                super::attach::attach_handshake(
                                    ws,
                                    identity,
                                    pub_key,
                                    machine_id,
                                    &session_id,
                                    epoch,
                                )
                                .await
                                .map_err(|error| {
                                    unavailable(format!("relay attach handshake failed: {error}"))
                                })
                            });
                        return Box::pin(leg)
                            .await
                            .map(|leg| (leg, start.elapsed()))
                            .map_err(|error| {
                                *relay_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(error);
                            });
                    }
                    let candidate_direct_epoch = candidate.direct_epoch;
                    let budget = candidate
                        .probe_budget
                        .unwrap_or(super::path_select::PATH_PROBE_DEADLINE);
                    // The first winner aborts the other candidates, but a dead direct route must
                    // still be retired, and Windows needs about 2 s to refuse a loopback connect,
                    // longer than the relay needs to win. The dial is its own task, bounded by the
                    // probe budget, so that its verdict outlives the race.
                    let dial = tokio::spawn(tokio::time::timeout(budget, async move {
                        dial_direct_attach(
                            &candidate.base_origin,
                            &identity,
                            &pub_key,
                            &machine_id,
                            &epoch,
                        )
                        .await
                        .map_err(|cause| {
                            // Only retire a direct route on a confirmed transport dial failure
                            // during a primary (`All`) attach when no live Direct mux is already
                            // serving traffic — never on HTTP/handshake refusals or speculative
                            // promotions (`DirectOnly` / `NonRelayOnly`), and always fenced by
                            // the epoch captured atomically with `candidate.base_origin`.
                            if path == AttachPath::Direct
                                && scope == CandidateScope::All
                                && matches!(cause, DirectDialError::Transport(_))
                            {
                                if let (Some(hid), Some(epoch)) =
                                    (host_id.as_deref(), candidate_direct_epoch)
                                {
                                    if !super::relay_mux::is_direct_live(hid) {
                                        super::direct_route::GLOBAL_DIRECT_ROUTES
                                            .mark_disconnected(
                                                hid,
                                                epoch,
                                                std::time::Instant::now(),
                                            );
                                    }
                                }
                            }
                            record_candidate_failure(failures.as_ref(), path, cause.into_message())
                        })
                    }));
                    let attached = dial.await.map_err(|_| ())?.map_err(|_| ())??;
                    direct_attached.store(true, Ordering::SeqCst);
                    Ok(((attached, None), start.elapsed()))
                }
            },
        )
        .await;

        if let Some(winner) = selected {
            if winner.path == AttachPath::SshForward {
                super::ssh_forward::record_verified_origin(&winner.base_origin, machine_id);
            }
            if let Some(host_id) = host_id.filter(|_| scope == CandidateScope::All) {
                super::direct_route::GLOBAL_DIRECT_ROUTES
                    .record_active_transport(host_id, winner.path);
            }
            let (stream, home) = winner.channel;
            let via = DialedVia {
                path: winner.path,
                home,
                direct_epoch: winner.direct_epoch,
            };
            return Ok((stream, via));
        }
        if let Some(err) = relay_error.lock().unwrap_or_else(|p| p.into_inner()).take() {
            tracing::warn!(
                host_id = host_id.unwrap_or("-"),
                machine_id = %machine_id,
                code = %err.code,
                cause = %describe_client_error(&err),
                failures = %describe_candidate_failures(candidate_failures.as_ref()),
                "paired host egress unavailable: relay candidate reported the cause"
            );
            return Err(err);
        }
        if scope == CandidateScope::NonRelayOnly {
            tracing::debug!(
                host_id = host_id.unwrap_or("-"),
                machine_id = %machine_id,
                candidates = candidates.len(),
                failures = %describe_candidate_failures(candidate_failures.as_ref()),
                "paired host mux promotion did not reach a faster non-relay path"
            );
        } else {
            tracing::warn!(
                host_id = host_id.unwrap_or("-"),
                machine_id = %machine_id,
                candidates = candidates.len(),
                failures = %describe_candidate_failures(candidate_failures.as_ref()),
                "paired host egress unavailable: every attach candidate failed"
            );
        }
        Err(ClientError::local("HOST_UNAVAILABLE"))
    })
    .await
    .map_err(|_| ClientError::local("TIMEOUT"))?
}

impl SecureHttpSession {
    #[cfg(any(test, feature = "test-support"))]
    pub fn over(stream: RelayAttachedStream) -> Self {
        let via = AttachPath::Relay.into();
        Self { stream, via }
    }

    /// Attaches through one origin that leads straight to the machine's gateway - an `ssh -W`
    /// forward - with no relay candidate. Only the machine holding `attach`'s static key under
    /// `machine_id` completes the Noise IK handshake, so whatever answers the forward is proven.
    pub async fn establish_forward(
        origin: &str,
        machine_id: &str,
        attach: &HostAttach,
    ) -> Result<Self, ClientError> {
        let identity = ferryx_foundation::task::spawn_blocking(|| {
            ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(
                &client_attach_dir()?,
            )
            .map_err(|_| ClientError::local("ATTACH_IDENTITY_UNAVAILABLE"))
        })
        .await
        .map_err(|_| ClientError::local("INTERNAL_ERROR"))??;
        let attached = tokio::time::timeout(
            ESTABLISH_TIMEOUT,
            dial_direct_attach(
                origin,
                &identity,
                &attach.machine_attach_public_key,
                machine_id,
                &attach.enrollment_epoch,
            ),
        )
        .await
        .map_err(|_| ClientError::local("TIMEOUT"))?;
        let via = AttachPath::SshForward.into();
        attached
            .map(|stream| Self { stream, via })
            .map_err(|cause| {
                let cause = cause.into_message();
                tracing::warn!(machine_id = %machine_id, "forwarded attach failed: {cause}");
                ClientError::local("HOST_UNAVAILABLE")
            })
    }

    pub async fn establish(
        http: &reqwest::Client,
        host_id: Option<&str>,
        relay_origin: &str,
        allocation_bearer: &str,
        machine_id: &str,
        attach: &HostAttach,
        published_origins: &[PublishedOrigin],
    ) -> Result<Self, ClientError> {
        establish_stream(
            http,
            host_id,
            relay_origin,
            allocation_bearer,
            machine_id,
            StreamTarget {
                attach,
                kind: SessionKind::Http,
                display_label: "",
                ssh_host_id: None,
                deadline: establish_deadline(),
                scope: CandidateScope::All,
                past_offline_pause: false,
            },
            published_origins,
        )
        .await
    }

    /// Turns a session that carried no request into a mux to the same host, so that its round
    /// trip can be measured with [`RelayMuxClient::measure_rtt`].
    pub async fn into_mux(self) -> Result<Arc<RelayMuxClient>, MuxHandshakeError> {
        relay_mux::handshake_stream(self.stream).await
    }

    /// Sends one request and reads one complete response. On failure the second value says
    /// whether any request byte may have reached the machine. The bool in the answer says
    /// whether the session can carry another request.
    pub async fn request(
        &mut self,
        method: &str,
        path_and_query: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<(HttpResponse, bool), (ClientError, bool)> {
        let bytes = encode_request(method, path_and_query, headers, body)
            .map_err(|error| (error, false))?;
        let mut sent_any = false;
        for chunk in bytes.chunks(MAX_ATTACH_PLAINTEXT) {
            if self.stream.send_frame(chunk).await.is_err() {
                return Err((ClientError::local("HOST_UNAVAILABLE"), sent_any));
            }
            sent_any = true;
        }
        let mut buf = Vec::new();
        loop {
            if let Some((response, consumed)) =
                parse_response(&buf, limit).map_err(|error| (error, true))?
            {
                let close = response
                    .header("connection")
                    .is_some_and(|value| value.eq_ignore_ascii_case("close"));
                return Ok((response, consumed == buf.len() && !close));
            }
            let frame = self
                .stream
                .recv_frame()
                .await
                .map_err(|_| (ClientError::local("HOST_UNAVAILABLE"), true))?;
            buf.extend_from_slice(&frame);
        }
    }
}

/// Everything needed to reach one paired host generation end-to-end encrypted.
pub struct SecureTarget<'a> {
    pub http: &'a reqwest::Client,
    pub host_id: &'a str,
    pub generation: u64,
    pub relay_origin: &'a str,
    pub machine_id: &'a str,
    pub display_label: &'a str,
    pub ssh_host_id: Option<&'a str>,
    pub attach: &'a HostAttach,
    pub bearer: &'a str,
    /// Origins the host advertised for itself, raced before the relay is preferred. Empty
    /// keeps the historical relay-only behaviour.
    pub published_origins: &'a [PublishedOrigin],
    /// Lifetime class the relay applies to a socket opened on this target.
    pub session_kind: SessionKind,
}

impl<'a> SecureTarget<'a> {
    fn stream_target(
        &self,
        kind: SessionKind,
        deadline: tokio::time::Instant,
        scope: CandidateScope,
    ) -> StreamTarget<'a> {
        StreamTarget {
            attach: self.attach,
            kind,
            display_label: self.display_label,
            ssh_host_id: self.ssh_host_id,
            deadline,
            scope,
            past_offline_pause: false,
        }
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<SecureHttpSession>>>;
/// One shared session per host generation; requests on it are serialized by its lock.
static SESSIONS: LazyLock<Mutex<HashMap<(String, u64), Slot>>> = LazyLock::new(Default::default);

fn session_slot(host_id: &str, generation: u64) -> Slot {
    let mut sessions = SESSIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // A re-pair or forget retires every older generation's session.
    sessions.retain(|(id, current), _| id != host_id || *current == generation);
    Arc::clone(
        sessions
            .entry((host_id.to_owned(), generation))
            .or_default(),
    )
}

/// Drops the shared legacy sessions of a forgotten host (every generation) or of one revoked
/// generation (`Some`). A request still holding a session finishes on it; the session closes
/// when that request lets go of the retired slot.
pub fn evict_sessions(host_id: &str, generation: Option<u64>) {
    SESSIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|(id, current), _| {
            id != host_id || generation.is_some_and(|retired| *current != retired)
        });
}

/// A request that failed in transport may be sent again only when that is harmless: it is
/// idempotent, or it provably never reached the host.
fn may_replay(idempotent: bool, reached: bool) -> bool {
    idempotent || !reached
}

/// The error for a request that failed in transport. A non-idempotent request that may already
/// have reached the host has an unknown outcome: it is marked ambiguous so the caller
/// reconciles instead of sending it again.
fn transport_failure(mut error: ClientError, reached: bool, idempotent: bool) -> ClientError {
    if error.code == "HOST_UNAVAILABLE" && !may_replay(idempotent, reached) {
        error.ambiguous = true;
    }
    error
}

/// Maps a tunnel/mux WebSocket upgrade failure. Inside an E2E tunnel every HTTP upgrade response
/// comes directly from the host's loopback gateway (never from a plaintext relay proxy), so
/// structured 4xx and 5xx gateway refusals keep their machine error payloads across every path.
fn websocket_upgrade_error(error: tungstenite::Error) -> ClientError {
    super::client::map_websocket_upgrade_error(error, false)
}

fn mark_direct_disconnected_if_evicted(
    host_id: &str,
    path: AttachPath,
    evicted_epoch: Option<Option<u64>>,
) {
    if path == AttachPath::Direct {
        if let Some(Some(epoch)) = evicted_epoch {
            super::direct_route::GLOBAL_DIRECT_ROUTES.mark_disconnected(
                host_id,
                epoch,
                std::time::Instant::now(),
            );
        }
    }
}

fn has_non_relay_candidates(target: &SecureTarget<'_>) -> bool {
    target.ssh_host_id.is_some()
        || !target.published_origins.is_empty()
        || !target.display_label.trim().is_empty()
        || super::ssh_forward::verified_ssh_host_id(target.machine_id).is_some()
        || super::direct_route::GLOBAL_DIRECT_ROUTES
            .origin_for(target.host_id)
            .is_some()
}

/// An owned [`SecureTarget`], for dials that may outlive the request that asked for them.
struct HostRoute {
    http: reqwest::Client,
    /// `direct_route::network_epoch()` captured alongside `http`, so a route outliving a local
    /// network switch builds a fresh pool instead of reusing dead sockets from the old interface.
    http_epoch: u64,
    host_id: String,
    generation: u64,
    relay_origin: String,
    bearer: String,
    machine_id: String,
    display_label: String,
    ssh_host_id: Option<String>,
    attach: HostAttach,
    published_origins: Vec<PublishedOrigin>,
    /// The candidates the mux's first session may use.
    scope: CandidateScope,
    /// The direct route the latest direct session was dialed over.
    direct_epoch: Mutex<Option<u64>>,
}

impl HostRoute {
    fn of(target: &SecureTarget<'_>, scope: CandidateScope, http_epoch: u64) -> Arc<Self> {
        Arc::new(Self {
            scope,
            direct_epoch: Mutex::new(None),
            http: target.http.clone(),
            http_epoch,
            host_id: target.host_id.to_owned(),
            generation: target.generation,
            relay_origin: target.relay_origin.to_owned(),
            bearer: target.bearer.to_owned(),
            machine_id: target.machine_id.to_owned(),
            display_label: target.display_label.to_owned(),
            ssh_host_id: target.ssh_host_id.map(str::to_owned),
            attach: target.attach.clone(),
            published_origins: target.published_origins.to_vec(),
        })
    }

    fn mux_key(&self) -> MuxKey {
        MuxKey {
            host_id: self.host_id.clone(),
            generation: self.generation,
        }
    }

    /// One session for a mux, over the candidates of `scope`.
    async fn session(
        &self,
        http: &reqwest::Client,
        scope: CandidateScope,
        deadline: tokio::time::Instant,
        past_offline_pause: bool,
    ) -> Result<(RelayAttachedStream, DialedVia), ClientError> {
        let (stream, via) = establish_stream_with_path(
            http,
            Some(&self.host_id),
            &self.relay_origin,
            &self.bearer,
            &self.machine_id,
            StreamTarget {
                attach: &self.attach,
                kind: SessionKind::Http,
                display_label: &self.display_label,
                ssh_host_id: self.ssh_host_id.as_deref(),
                deadline,
                scope,
                past_offline_pause,
            },
            &self.published_origins,
        )
        .await?;
        if via.path == AttachPath::Direct {
            *self.direct_epoch() = via.direct_epoch;
        }
        Ok((stream, via))
    }

    fn direct_epoch(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        self.direct_epoch.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A mux whose first session this route establishes, resumable when the host allows.
    async fn dial_mux(
        self: &Arc<Self>,
        deadline: tokio::time::Instant,
    ) -> Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>> {
        relay_mux::dial_mux(
            &self.mux_key(),
            Arc::clone(self),
            mux_resume_enabled(),
            deadline,
        )
        .await
    }
}

impl Redial for HostRoute {
    type Stream = WebSocketByteStream<MaybeTlsStream<TcpStream>>;

    async fn establish(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<(RelayAttachedStream, DialedVia), ClientError> {
        if super::direct_route::network_epoch() != self.http_epoch {
            let fresh = super::client::shared_http();
            return self.session(&fresh, self.scope, deadline, false).await;
        }
        self.session(&self.http, self.scope, deadline, false).await
    }

    async fn dial(
        &self,
        routes: Routes,
        deadline: tokio::time::Instant,
    ) -> Result<(RelayAttachedStream, DialedVia), ClientError> {
        // A client of its own: a pooled connection may have died with the one being replaced.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| ClientError::local("INTERNAL_ERROR"))?;
        let scope = match routes {
            Routes::All => CandidateScope::All,
            Routes::Relay => CandidateScope::RelayOnly,
            Routes::NonRelay => CandidateScope::NonRelayOnly,
        };
        self.session(&http, scope, deadline, true).await
    }

    fn machine_offline(&self) -> bool {
        let now = std::time::Instant::now();
        // A failed home is followed by the canonical relay, and either may have answered last.
        [
            DialOrigin::canonical(&self.relay_origin),
            home_route::dial_origin(Some(&self.host_id), &self.relay_origin),
        ]
        .iter()
        .any(|dial| offline_gate_active(dial.origin.trim_end_matches('/'), &self.machine_id, now))
    }

    fn direct_lost(&self) {
        let epoch = *self.direct_epoch();
        mark_direct_disconnected_if_evicted(&self.host_id, AttachPath::Direct, Some(epoch));
    }

    fn attached(&self, path: AttachPath) {
        super::direct_route::GLOBAL_DIRECT_ROUTES.record_active_transport(&self.host_id, path);
    }

    fn refused(&self, reply: ResumeReply) {
        // A host that lost the stream still resumes new ones; any other refusal stands (D10).
        if reply != ResumeReply::Denied(ResumeDenial::Unknown) {
            relay_mux::skip_resume(&self.mux_key());
        }
    }
}

fn maybe_spawn_relay_promotion(
    target: &SecureTarget<'_>,
    lane: MuxLane,
    key: &MuxKey,
    http_epoch: u64,
) {
    if !has_non_relay_candidates(target) {
        return;
    }
    let Some(permit) = relay_mux::try_begin_promotion(lane, key) else {
        return;
    };
    let route = HostRoute::of(target, CandidateScope::NonRelayOnly, http_epoch);

    ferryx_foundation::task::spawn(async move {
        let deadline = establish_deadline();
        let dialed = match route.dial_mux(deadline).await {
            Ok((mux, via)) if via.path != AttachPath::Relay => {
                Some((mux, via.path, via.direct_epoch))
            }
            Ok(_) => None,
            Err(error) => {
                tracing::debug!(
                    host_id = %route.host_id,
                    generation = route.generation,
                    ?error,
                    "paired host mux promotion dial failed"
                );
                None
            }
        };

        if let Some(promoted_path) = permit.finish_if_as_fast(dialed).await {
            super::direct_route::GLOBAL_DIRECT_ROUTES
                .record_active_transport(&route.host_id, promoted_path);
            tracing::info!(
                host_id = %route.host_id,
                generation = route.generation,
                path = ?promoted_path,
                "promoted paired host mux off relay"
            );
        }
    });
}

/// The lane of a request or socket to `path_and_query` (D21): command streams, file contents and
/// socket forwarding go on the bulk mux.
fn mux_lane(path_and_query: &str) -> MuxLane {
    let path = path_and_query
        .split_once('?')
        .map_or(path_and_query, |(path, _)| path);
    if path.starts_with("/api/v1/workspace/worktree-file-stream/") {
        return MuxLane::Bulk;
    }
    match path {
        "/api/v1/exec/stream"
        | "/api/v1/cloud/socket"
        | "/api/v1/tunnel/tcp"
        | "/api/v1/workspace/file-read"
        | "/api/v1/workspace/worktree-file-read"
        | "/api/v1/workspace/worktree-file-stream-open"
        | "/api/v1/workspace/file-write"
        | "/api/v1/workspace/paste-upload" => MuxLane::Bulk,
        _ => MuxLane::Interactive,
    }
}

/// Opens one channel on the host's mux of `lane`, dialing it when absent. The shared dial runs in a
/// detached task with its own full establishment budget so one expiring or cancelled caller cannot
/// abort or poison concurrent waiters; this caller's wait, on that dial or on a detached mux, still
/// ends at `wait_deadline`.
async fn open_mux_channel(
    target: &SecureTarget<'_>,
    lane: MuxLane,
    wait_deadline: tokio::time::Instant,
    http_epoch: u64,
) -> Result<OpenChannelOutcome, ClientError> {
    if tokio::time::Instant::now() >= wait_deadline {
        return Err(ClientError::local("TIMEOUT"));
    }
    let key = MuxKey {
        host_id: target.host_id.to_owned(),
        generation: target.generation,
    };
    let route = HostRoute::of(target, CandidateScope::All, http_epoch);
    let open = relay_mux::open_lane_channel_with(lane, key.clone(), move || async move {
        route.dial_mux(establish_deadline()).await
    });
    let outcome = tokio::time::timeout_at(wait_deadline, open)
        .await
        .unwrap_or_else(|_| Err(ClientError::local("TIMEOUT")))?;
    if let OpenChannelOutcome::Stream { path, reused, .. } = &outcome {
        if *reused {
            super::direct_route::GLOBAL_DIRECT_ROUTES
                .record_active_transport(target.host_id, *path);
        }
        if *path == AttachPath::Relay {
            maybe_spawn_relay_promotion(target, lane, &key, http_epoch);
        } else if *path != AttachPath::Direct
            && super::direct_route::GLOBAL_DIRECT_ROUTES
                .origin_for(target.host_id)
                .is_some()
        {
            maybe_spawn_direct_promotion(target, lane, &key, http_epoch);
        }
    }
    Ok(outcome)
}

async fn dial_direct_promotion_mux(
    route: &Arc<HostRoute>,
    deadline: tokio::time::Instant,
) -> Option<(Arc<RelayMuxClient>, AttachPath, Option<u64>)> {
    match route.dial_mux(deadline).await {
        Ok((mux, via)) if via.path == AttachPath::Direct => Some((mux, via.path, via.direct_epoch)),
        Ok(_) => None,
        Err(error) => {
            tracing::debug!(
                host_id = %route.host_id,
                generation = route.generation,
                ?error,
                "paired host direct mux promotion dial failed"
            );
            None
        }
    }
}

fn maybe_spawn_direct_promotion(
    target: &SecureTarget<'_>,
    lane: MuxLane,
    key: &MuxKey,
    http_epoch: u64,
) {
    let relay_mux::DirectPromotionAction::Dial(permit) =
        relay_mux::begin_or_wait_direct_promotion(lane, key)
    else {
        return;
    };
    let route = HostRoute::of(target, CandidateScope::DirectOnly, http_epoch);

    ferryx_foundation::task::spawn(async move {
        let deadline = establish_deadline();
        let dialed = dial_direct_promotion_mux(&route, deadline).await;
        if let Some(promoted_path) = permit.finish_with_epoch(dialed) {
            tracing::info!(
                host_id = %route.host_id,
                generation = route.generation,
                path = ?promoted_path,
                "promoted paired host mux to direct"
            );
        }
    });
}

/// Promotes a live non-`Direct` mux (`Relay` or `SshForward`) on `lane` onto the verified QUIC
/// `Direct` route synchronously, coalescing concurrent callers onto one mux handshake.
async fn promote_lane_to_direct(target: &SecureTarget<'_>, lane: MuxLane) -> bool {
    if super::direct_route::GLOBAL_DIRECT_ROUTES
        .origin_for(target.host_id)
        .is_none()
    {
        return false;
    }
    let key = MuxKey {
        host_id: target.host_id.to_owned(),
        generation: target.generation,
    };
    match relay_mux::begin_or_wait_direct_promotion(lane, &key) {
        relay_mux::DirectPromotionAction::AlreadyDirect => true,
        relay_mux::DirectPromotionAction::NotNeeded | relay_mux::DirectPromotionAction::Backoff => {
            false
        }
        relay_mux::DirectPromotionAction::Wait(mut rx) => {
            let deadline = tokio::time::Instant::now() + DIRECT_PROMOTE_BUDGET;
            let _ = tokio::time::timeout_at(deadline, rx.wait_for(|done| done.is_some())).await;
            relay_mux::active_path_in_lane(lane, target.host_id) == Some(AttachPath::Direct)
        }
        relay_mux::DirectPromotionAction::Dial(permit) => {
            let entry_epoch = super::direct_route::network_epoch();
            let deadline = tokio::time::Instant::now() + DIRECT_PROMOTE_BUDGET;
            let route = HostRoute::of(target, CandidateScope::DirectOnly, entry_epoch);
            let dialed = dial_direct_promotion_mux(&route, deadline).await;
            let promoted = permit.finish_with_epoch(dialed);
            if let Some(promoted_path) = promoted {
                tracing::info!(
                    host_id = %target.host_id,
                    generation = target.generation,
                    ?lane,
                    path = ?promoted_path,
                    "promoted paired host mux to direct"
                );
            }
            promoted == Some(AttachPath::Direct)
        }
    }
}

/// Promotes the host's live interactive non-`Direct` mux onto the verified QUIC `Direct` route.
pub async fn promote_mux_to_direct(target: &SecureTarget<'_>) -> bool {
    promote_lane_to_direct(target, MuxLane::Interactive).await
}

/// Promotes whichever mux lane carries `path_and_query` (`Interactive` or `Bulk`) onto the
/// verified QUIC `Direct` route.
pub async fn promote_mux_to_direct_for_path(
    target: &SecureTarget<'_>,
    path_and_query: &str,
) -> bool {
    promote_lane_to_direct(target, mux_lane(path_and_query)).await
}

pub async fn mux_http_request(
    stream: &mut RelayMuxStream,
    method: &str,
    path_and_query: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    limit: usize,
) -> Result<HttpResponse, (ClientError, bool)> {
    mux_http_request_with_probe_delay(
        stream,
        method,
        path_and_query,
        headers,
        body,
        limit,
        MUX_SILENT_PROBE_DELAY,
    )
    .await
}

async fn mux_http_request_with_probe_delay(
    stream: &mut RelayMuxStream,
    method: &str,
    path_and_query: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    limit: usize,
    probe_delay: Duration,
) -> Result<HttpResponse, (ClientError, bool)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bytes =
        encode_request(method, path_and_query, headers, body).map_err(|error| (error, false))?;
    if let Err(error) = stream.write_all(&bytes).await {
        tracing::warn!(%error, "paired host mux request write failed");
        return Err((ClientError::local("HOST_UNAVAILABLE"), false));
    }
    // The channel stays open for writing until the response has arrived: the request names
    // its own length, and a half-close here reaches the host's gateway as a TCP EOF, which
    // hyper (half_close off) treats as an aborted request and answers by dropping the
    // connection with no response. Dropping the stream closes the channel afterwards.
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut probed = probe_delay.is_zero();
    let probe_sleep = tokio::time::sleep(probe_delay);
    tokio::pin!(probe_sleep);
    loop {
        if let Some((response, _consumed)) =
            parse_response(&buf, limit).map_err(|error| (error, true))?
        {
            return Ok(response);
        }
        let read_result = if !probed && buf.is_empty() {
            tokio::select! {
                result = stream.read(&mut chunk) => Some(result),
                () = &mut probe_sleep => {
                    probed = true;
                    stream.probe_liveness_now();
                    None
                }
            }
        } else {
            Some(stream.read(&mut chunk).await)
        };
        let Some(read_result) = read_result else {
            continue;
        };
        match read_result {
            Ok(0) => {
                tracing::warn!(
                    buffered = buf.len(),
                    "paired host mux request read ended before a response"
                );
                return Err((ClientError::local("HOST_UNAVAILABLE"), true));
            }
            Err(error) => {
                tracing::warn!(%error, buffered = buf.len(), "paired host mux request read failed");
                return Err((ClientError::local("HOST_UNAVAILABLE"), true));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// Sends one request over the host's shared encrypted session, establishing it when
/// absent. The session is taken out of its slot while in use, so a cancelled caller drops
/// it instead of leaving half a response behind. A reused session that turns out broken is
/// replaced once; the request is replayed only when it is idempotent or provably unsent.
pub async fn shared_request(
    target: &SecureTarget<'_>,
    method: &str,
    path_and_query: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    limit: usize,
    idempotent: bool,
) -> Result<HttpResponse, ClientError> {
    // A mux stream that breaks under a request says nothing about the host: drop the channel
    // so the next caller dials fresh, and answer this request through the legacy per-stream
    // tunnel instead of failing it. A request that may already have reached the host is
    // replayed only when it is idempotent.
    //
    // Every establishment below - the mux, its one fresh redial and the legacy tunnel - shares
    // ONE deadline: each mux step is capped below the total budget so a stalled mux leaves room
    // for the legacy tunnel without outlasting the caller's 30 s budget.
    let entry_epoch = super::direct_route::network_epoch();
    let deadline = establish_deadline();
    let initial_mux_deadline = deadline.min(tokio::time::Instant::now() + MUX_ESTABLISH_BUDGET);
    let mut mux_error: Option<ClientError> = None;
    let lane = mux_lane(path_and_query);
    match open_mux_channel(target, lane, initial_mux_deadline, entry_epoch).await {
        Ok(OpenChannelOutcome::Stream {
            mut stream,
            path,
            slot_id,
            reused,
        }) => {
            match mux_http_request(&mut stream, method, path_and_query, headers, body, limit).await
            {
                Ok(response) => return Ok(response),
                Err((error, reached)) if error.code == "HOST_UNAVAILABLE" => {
                    let evicted = relay_mux::evict_dead_slot(
                        lane,
                        target.host_id,
                        target.generation,
                        slot_id,
                    );
                    mark_direct_disconnected_if_evicted(target.host_id, path, evicted);
                    if may_replay(idempotent, reached) {
                        // One fresh mux dial (or fresh channel when the mux stayed alive and only
                        // this single channel hit EOF) before falling back to a legacy session.
                        if reused {
                            let redial_deadline =
                                deadline.min(tokio::time::Instant::now() + MUX_REDIAL_BUDGET);
                            match open_mux_channel(target, lane, redial_deadline, entry_epoch).await
                            {
                                Ok(OpenChannelOutcome::Stream {
                                    stream: mut fresh,
                                    path: fresh_path,
                                    slot_id: fresh_slot_id,
                                    ..
                                }) => {
                                    match mux_http_request(
                                        &mut fresh,
                                        method,
                                        path_and_query,
                                        headers,
                                        body,
                                        limit,
                                    )
                                    .await
                                    {
                                        Ok(response) => return Ok(response),
                                        Err((error, sent)) if error.code == "HOST_UNAVAILABLE" => {
                                            let evicted = relay_mux::evict_dead_slot(
                                                lane,
                                                target.host_id,
                                                target.generation,
                                                fresh_slot_id,
                                            );
                                            mark_direct_disconnected_if_evicted(
                                                target.host_id,
                                                fresh_path,
                                                evicted,
                                            );
                                            // The fresh channel may have carried the request
                                            // to the host: never resend a mutation then.
                                            let error = transport_failure(error, sent, idempotent);
                                            if !may_replay(idempotent, sent) {
                                                return Err(error);
                                            }
                                            mux_error = Some(error);
                                        }
                                        Err((error, _)) => return Err(error),
                                    }
                                }
                                Ok(OpenChannelOutcome::UseLegacy) => mux_error = Some(error),
                                Err(fresh) => mux_error = Some(fresh),
                            }
                        } else {
                            mux_error = Some(error);
                        }
                    } else {
                        return Err(transport_failure(error, reached, idempotent));
                    }
                }
                Err((error, _)) => return Err(error),
            }
        }
        Ok(OpenChannelOutcome::UseLegacy) => {}
        Err(error) => mux_error = Some(error),
    }
    if let Some(error) = mux_error {
        // Definitive refusals and rate limits cannot be cured by a legacy tunnel, and an already
        // spent budget cannot wait for one.
        if is_terminal_mux_error(&error.code) || tokio::time::Instant::now() >= deadline {
            return Err(error);
        }
        tracing::warn!(
            host = %target.host_id,
            generation = target.generation,
            code = %error.code,
            "paired host mux request failed; answering through the legacy tunnel"
        );
    }
    let slot = session_slot(target.host_id, target.generation);
    // Queueing behind another request's legacy establishment spends the same budget.
    let mut guard = tokio::time::timeout_at(deadline, slot.lock())
        .await
        .map_err(|_| ClientError::local("TIMEOUT"))?;
    let establish = || async {
        let refreshed =
            (super::direct_route::network_epoch() != entry_epoch).then(super::client::shared_http);
        let http = refreshed.as_ref().unwrap_or(target.http);
        establish_stream(
            http,
            Some(target.host_id),
            target.relay_origin,
            target.bearer,
            target.machine_id,
            target.stream_target(SessionKind::Http, deadline, CandidateScope::All),
            target.published_origins,
        )
        .await
    };
    let live = guard
        .take()
        .filter(|session| session.via.is_current(target.host_id));
    let (mut session, reused) = match live {
        Some(session) => (session, true),
        None => (establish().await?, false),
    };
    match session
        .request(method, path_and_query, headers, body, limit)
        .await
    {
        Ok((response, reusable)) => {
            if reusable {
                *guard = Some(session);
            }
            Ok(response)
        }
        Err((error, reached))
            if reused && error.code == "HOST_UNAVAILABLE" && may_replay(idempotent, reached) =>
        {
            drop(session);
            let mut fresh = establish().await?;
            let (response, reusable) = fresh
                .request(method, path_and_query, headers, body, limit)
                .await
                .map_err(|(error, reached)| transport_failure(error, reached, idempotent))?;
            if reusable {
                *guard = Some(fresh);
            }
            Ok(response)
        }
        Err((error, reached)) => Err(transport_failure(error, reached, idempotent)),
    }
}

/// One request on a relay session of its own. The shared mux and legacy session may have taken a
/// direct path, and the host tells a relayed device by the session that carried its request.
pub async fn relay_request(
    target: &SecureTarget<'_>,
    method: &str,
    path_and_query: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    limit: usize,
    idempotent: bool,
) -> Result<HttpResponse, ClientError> {
    let mut session = establish_stream(
        target.http,
        Some(target.host_id),
        target.relay_origin,
        target.bearer,
        target.machine_id,
        StreamTarget {
            attach: target.attach,
            kind: target.session_kind,
            display_label: "",
            ssh_host_id: None,
            deadline: establish_deadline(),
            scope: CandidateScope::RelayOnly,
            past_offline_pause: false,
        },
        &[],
    )
    .await?;
    session
        .request(method, path_and_query, headers, body, limit)
        .await
        .map(|(response, _)| response)
        .map_err(|(error, reached)| transport_failure(error, reached, idempotent))
}

/// Opens a WebSocket to the machine's gateway inside the shared `FXMUX1` mux (or a fresh
/// encrypted session for RemoteDesktop / legacy daemons). The bearer travels inside the tunnel,
/// so no socket ticket is minted.
pub async fn open_secure_websocket(
    target: &SecureTarget<'_>,
    path_and_query: &str,
    config: WebSocketConfig,
) -> Result<PairedSocket, ClientError> {
    open_secure_websocket_with_path(target, path_and_query, None, config)
        .await
        .map(|(socket, _)| socket)
}

async fn upgrade_mux_websocket(
    request: tungstenite::handshake::client::Request,
    stream: RelayMuxStream,
    config: WebSocketConfig,
    lane: MuxLane,
    host_id: &str,
    generation: u64,
    slot_id: u64,
    upgrade_deadline: tokio::time::Instant,
    probe_delay: Duration,
) -> Result<
    Result<(PairedSocket, tungstenite::handshake::client::Response), tungstenite::Error>,
    tokio::time::error::Elapsed,
> {
    let upgrade = upgrade_websocket(
        request,
        MaybeTlsStream::Plain(PairedStream::Mux(stream)),
        config,
    );
    tokio::pin!(upgrade);
    let probe_sleep = tokio::time::sleep(probe_delay);
    tokio::pin!(probe_sleep);
    let mut probed = probe_delay.is_zero();
    tokio::time::timeout_at(upgrade_deadline, async {
        loop {
            if !probed {
                tokio::select! {
                    result = &mut upgrade => return result,
                    () = &mut probe_sleep => {
                        probed = true;
                        relay_mux::probe_slot_liveness(lane, host_id, generation, slot_id);
                    }
                }
            } else {
                return upgrade.await;
            }
        }
    })
    .await
}

/// [`open_secure_websocket`] that also reports the path. `rd_share` names the remote desktop
/// share the socket uses; the host serves a share only to a relay session, so it never goes direct.
pub async fn open_secure_websocket_with_path(
    target: &SecureTarget<'_>,
    path_and_query: &str,
    rd_share: Option<&str>,
    config: WebSocketConfig,
) -> Result<(PairedSocket, AttachPath), ClientError> {
    let invalid = || ClientError::local("INVALID_REQUEST");
    let build_request = || -> Result<tungstenite::handshake::client::Request, ClientError> {
        let mut request = format!("ws://localhost{path_and_query}")
            .into_client_request()
            .map_err(|_| invalid())?;
        let headers = request.headers_mut();
        headers.insert(
            "authorization",
            format!("Bearer {}", target.bearer)
                .parse()
                .map_err(|_| invalid())?,
        );
        headers.insert(
            CLIENT_BUILD_HEADER,
            CLIENT_BUILD.parse().map_err(|_| invalid())?,
        );
        if let Some(share) = rd_share {
            headers.insert(
                super::client::RD_SHARE_HEADER,
                share.parse().map_err(|_| invalid())?,
            );
        }
        request_typed_refusal(headers, path_and_query);
        Ok(request)
    };

    let entry_epoch = super::direct_route::network_epoch();
    let deadline = establish_deadline();
    let lane = mux_lane(path_and_query);
    let mut mux_error: Option<ClientError> = None;
    if target.session_kind != SessionKind::RemoteDesktop {
        let initial_mux_deadline = deadline.min(tokio::time::Instant::now() + MUX_ESTABLISH_BUDGET);
        match open_mux_channel(target, lane, initial_mux_deadline, entry_epoch).await {
            Ok(OpenChannelOutcome::Stream {
                stream,
                path,
                slot_id,
                reused,
            }) => {
                let request = build_request()?;
                let upgrade_deadline =
                    deadline.min(tokio::time::Instant::now() + MUX_ESTABLISH_BUDGET);
                let first = upgrade_mux_websocket(
                    request,
                    stream,
                    config,
                    lane,
                    target.host_id,
                    target.generation,
                    slot_id,
                    upgrade_deadline,
                    MUX_SILENT_PROBE_DELAY,
                )
                .await;
                match first {
                    Ok(Ok((socket, _))) => return Ok((socket, path)),
                    Ok(Err(error @ tungstenite::Error::Http(_))) => {
                        return Err(websocket_upgrade_error(error));
                    }
                    first_failure => {
                        let timed_out = first_failure.is_err();
                        let first_client_err = match first_failure {
                            Err(_) => ClientError::local("TIMEOUT"),
                            Ok(Err(error)) => websocket_upgrade_error(error),
                            Ok(Ok(_)) => unreachable!(),
                        };
                        let evicted = relay_mux::evict_dead_slot(
                            lane,
                            target.host_id,
                            target.generation,
                            slot_id,
                        );
                        mark_direct_disconnected_if_evicted(target.host_id, path, evicted);
                        // Retry on a fresh mux channel once when the reused mux died or closed; if
                        // the reused mux timed out while still answering Ping, skip reusing the
                        // same slot and let the legacy tunnel below answer within `deadline`.
                        if reused && (evicted.is_some() || !timed_out) {
                            let redial_deadline =
                                deadline.min(tokio::time::Instant::now() + MUX_REDIAL_BUDGET);
                            match open_mux_channel(target, lane, redial_deadline, entry_epoch).await
                            {
                                Ok(OpenChannelOutcome::Stream {
                                    stream,
                                    path,
                                    slot_id: retry_slot_id,
                                    ..
                                }) => {
                                    let request = build_request()?;
                                    let retry_upgrade_deadline = deadline
                                        .min(tokio::time::Instant::now() + MUX_REDIAL_BUDGET);
                                    let retry = upgrade_mux_websocket(
                                        request,
                                        stream,
                                        config,
                                        lane,
                                        target.host_id,
                                        target.generation,
                                        retry_slot_id,
                                        retry_upgrade_deadline,
                                        MUX_SILENT_PROBE_DELAY,
                                    )
                                    .await;
                                    match retry {
                                        Ok(Ok((socket, _))) => return Ok((socket, path)),
                                        Ok(Err(error @ tungstenite::Error::Http(_))) => {
                                            return Err(websocket_upgrade_error(error));
                                        }
                                        Err(_) => {
                                            let evicted = relay_mux::evict_dead_slot(
                                                lane,
                                                target.host_id,
                                                target.generation,
                                                retry_slot_id,
                                            );
                                            mark_direct_disconnected_if_evicted(
                                                target.host_id,
                                                path,
                                                evicted,
                                            );
                                            mux_error = Some(ClientError::local("TIMEOUT"));
                                        }
                                        Ok(Err(error)) => {
                                            let evicted = relay_mux::evict_dead_slot(
                                                lane,
                                                target.host_id,
                                                target.generation,
                                                retry_slot_id,
                                            );
                                            mark_direct_disconnected_if_evicted(
                                                target.host_id,
                                                path,
                                                evicted,
                                            );
                                            mux_error = Some(websocket_upgrade_error(error));
                                        }
                                    }
                                }
                                Ok(OpenChannelOutcome::UseLegacy) => {
                                    mux_error = Some(first_client_err);
                                }
                                Err(fresh_err) => {
                                    mux_error = Some(fresh_err);
                                }
                            }
                        } else {
                            mux_error = Some(first_client_err);
                        }
                    }
                }
            }
            Ok(OpenChannelOutcome::UseLegacy) => {}
            Err(error) => mux_error = Some(error),
        }
    }

    if let Some(error) = mux_error {
        if is_terminal_mux_error(&error.code) || tokio::time::Instant::now() >= deadline {
            return Err(error);
        }
        tracing::warn!(
            host = %target.host_id,
            generation = target.generation,
            code = %error.code,
            "paired host mux websocket failed; falling back to the legacy tunnel"
        );
    }

    let refreshed =
        (super::direct_route::network_epoch() != entry_epoch).then(super::client::shared_http);
    let http = refreshed.as_ref().unwrap_or(target.http);
    let (secure, DialedVia { path, .. }) = establish_stream_with_path(
        http,
        Some(target.host_id),
        target.relay_origin,
        target.bearer,
        target.machine_id,
        target.stream_target(
            target.session_kind,
            deadline,
            if rd_share.is_some() {
                CandidateScope::RelayOnly
            } else {
                CandidateScope::All
            },
        ),
        target.published_origins,
    )
    .await?;
    let (local, gateway) = tokio::io::duplex(256 * 1024);
    let session_kind = target.session_kind;
    ferryx_foundation::task::spawn(async move {
        // Ends when either side closes; dropping the socket closes `local`.
        if let Err(error) =
            ferryx_remote_core::session_transport::proxy_secure_to_gateway(secure, gateway).await
        {
            tracing::warn!(
                ?session_kind,
                %error,
                "paired host e2e tunnel splice ended with an error"
            );
        }
    });
    let request = build_request()?;
    let (socket, _) = tokio::time::timeout_at(
        deadline,
        upgrade_websocket(
            request,
            MaybeTlsStream::Plain(PairedStream::Tunnel(local)),
            config,
        ),
    )
    .await
    .map_err(|_| ClientError::local("TIMEOUT"))?
    .map_err(websocket_upgrade_error)?;
    Ok((socket, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay stub that records every allocation body and answers one opaque session.
    async fn allocation_relay() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&bodies);
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = Arc::clone(&recorded);
                async move {
                    let machine = body["machineId"].clone();
                    recorded.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "sessionId": "rd-session-1",
                        "machineId": machine,
                        "opaque": true,
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, bodies)
    }

    #[test]
    fn only_streams_contents_and_forwards_take_the_bulk_lane() {
        for path in [
            "/api/v1/exec/stream",
            "/api/v1/cloud/socket",
            "/api/v1/tunnel/tcp?host=127.0.0.1&port=5432",
            "/api/v1/workspace/file-read",
            "/api/v1/workspace/worktree-file-read",
            "/api/v1/workspace/worktree-file-stream-open",
            "/api/v1/workspace/worktree-file-stream/abc123",
            "/api/v1/workspace/file-write",
            "/api/v1/workspace/paste-upload",
        ] {
            assert_eq!(mux_lane(path), MuxLane::Bulk, "{path}");
        }
        for path in [
            "/api/v1/sessions/s1/terminal",
            "/api/v1/events",
            "/api/v1/workspace/file-list",
        ] {
            assert_eq!(mux_lane(path), MuxLane::Interactive, "{path}");
        }
    }

    #[tokio::test]
    async fn only_a_remote_desktop_allocation_declares_its_session_kind() {
        let (origin, bodies) = allocation_relay().await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let relay = DialOrigin::canonical(&origin);
        for kind in [SessionKind::Http, SessionKind::RemoteDesktop] {
            let id = allocate_e2e_session(
                &http,
                &relay,
                None,
                "token",
                "machine-a",
                kind,
                establish_deadline(),
            )
            .await
            .unwrap();
            assert_eq!(id, "rd-session-1");
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0], serde_json::json!({ "machineId": "machine-a" }));
        assert_eq!(
            bodies[1],
            serde_json::json!({ "machineId": "machine-a", "sessionKind": "remoteDesktop" })
        );
    }

    #[tokio::test]
    async fn allocate_e2e_session_respects_tight_deadline_on_hung_relay() {
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                axum::http::StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(65))
            .build()
            .unwrap();
        let relay = DialOrigin::canonical(&origin);
        let tight_deadline = tokio::time::Instant::now() + Duration::from_millis(150);

        let started = std::time::Instant::now();
        let err = allocate_e2e_session(
            &http,
            &relay,
            None,
            "token",
            "hung-relay-machine",
            SessionKind::Http,
            tight_deadline,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "TIMEOUT");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hung relay allocation must end at caller deadline, not 65s pool timeout"
        );
        server.abort();
    }

    /// A known host that has published a verified direct route must race it, not fall back to a
    /// relay-only dial: that regression is invisible at runtime (attach still succeeds, just
    /// slower and over the relay), so it has to be pinned here.
    #[test]
    fn a_published_direct_route_becomes_an_attach_candidate() {
        use super::super::direct_route::{DirectGuard, GLOBAL_DIRECT_ROUTES};

        let host_id = "candidate-test-host";
        let route = "http://127.0.0.1:43821";
        let epoch = GLOBAL_DIRECT_ROUTES
            .begin_attempt(host_id, std::time::Instant::now())
            .expect("the test host has no competing attempt");
        assert!(GLOBAL_DIRECT_ROUTES.publish(host_id, epoch, route.into(), DirectGuard::default()));

        let candidates =
            attach_candidates(Some(host_id), "https://relay.example.com", "m1", "tok", &[]);

        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].path, AttachPath::Direct);
        assert_eq!(candidates[0].base_origin, route);
        assert_eq!(candidates[0].expected_machine_id.as_deref(), Some("m1"));
        assert_eq!(candidates[1].path, AttachPath::Relay);
        assert_eq!(candidates[1].expected_machine_id.as_deref(), Some("m1"));

        GLOBAL_DIRECT_ROUTES.reset(host_id);
    }

    /// Grant redemption runs before the host record exists, so it must stay relay-only: a direct
    /// candidate there would be looked up under an id the machine never published.
    #[test]
    fn a_host_without_an_id_attaches_over_the_relay_only() {
        let candidates = attach_candidates(None, "https://relay.example.com", "m1", "tok", &[]);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, AttachPath::Relay);
    }

    #[test]
    fn a_content_length_response_completes_only_when_the_body_has_arrived() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        assert!(parse_response(&raw[..raw.len() - 3], 1024)
            .unwrap()
            .is_none());
        let (response, consumed) = parse_response(raw, 1024).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.header("content-type"), Some("application/json"));
        assert_eq!(response.body, b"{\"ok\":true}");
        assert_eq!(consumed, raw.len());
    }

    #[test]
    fn a_chunked_response_is_reassembled() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert!(parse_response(&raw[..raw.len() - 2], 1024)
            .unwrap()
            .is_none());
        let (response, consumed) = parse_response(raw, 1024).unwrap().unwrap();
        assert_eq!(response.body, b"{\"a\":1}");
        assert_eq!(consumed, raw.len());
    }

    #[test]
    fn an_over_limit_body_is_refused_before_it_is_buffered() {
        let declared = b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n";
        assert_eq!(
            parse_response(declared, 1024).unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n800\r\n";
        assert_eq!(
            parse_response(chunked, 1024).unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
    }

    #[test]
    fn a_bodyless_status_needs_no_length() {
        let raw = b"HTTP/1.1 204 No Content\r\n\r\n";
        let (response, consumed) = parse_response(raw, 16).unwrap().unwrap();
        assert_eq!(
            (response.status, response.body.len(), consumed),
            (204, 0, raw.len())
        );
    }

    #[test]
    fn an_old_relay_refusal_is_e2e_unsupported() {
        let e2e_required = br#"{"error":{"code":"E2E_REQUIRED","message":"x","retryable":false,"requestId":"","details":{}}}"#;
        for (status, body, expected_code) in [
            (404u16, &b""[..], "E2E_UNSUPPORTED"),
            (405, &b""[..], "E2E_UNSUPPORTED"),
            (401, &b"{}"[..], "E2E_UNSUPPORTED"),
            (401, &br#"{"code":"UNAUTHORIZED"}"#[..], "E2E_UNSUPPORTED"),
            (401, &br#"{"code":"TOKEN_REVOKED"}"#[..], "UNAUTHORIZED"),
            (
                404,
                &br#"{"code":"MACHINE_NOT_FOUND"}"#[..],
                "PAIRED_HOST_WRONG_MACHINE",
            ),
            (426, &b""[..], "REPAIR_REQUIRED"),
            (426, &e2e_required[..], "REPAIR_REQUIRED"),
            (409, &b""[..], "HOST_UNAVAILABLE"),
            (
                409,
                &br#"{"code":"MACHINE_OFFLINE"}"#[..],
                "HOST_UNAVAILABLE",
            ),
        ] {
            assert_eq!(
                allocation_error(status, body).code,
                expected_code,
                "status={status} body={}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// A relay that answers 429 pauses every allocation to it for its `Retry-After`, so a
    /// paired client stops spending the source IP's shared admission budget.
    #[tokio::test]
    async fn a_rate_limited_relay_is_not_asked_again_until_retry_after() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::RETRY_AFTER, "30")],
                        axum::Json(serde_json::json!({ "code": "RATE_LIMITED" })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let relay = DialOrigin::canonical(&origin);
        for _ in 0..3 {
            let error = allocate_e2e_session(
                &http,
                &relay,
                None,
                "token",
                "m1",
                SessionKind::Http,
                establish_deadline(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "RATE_LIMITED");
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let remaining = rate_limit_remaining(&origin).expect("the gate is closed");
        assert!(remaining > Duration::from_secs(25) && remaining <= Duration::from_secs(30));
        let now = std::time::Instant::now();
        assert!(rate_limit_active(&origin, now));
        assert!(!rate_limit_active(&origin, now + Duration::from_secs(31)));
        assert_eq!(
            rate_limit_remaining(&origin),
            None,
            "an expired gate reads as open"
        );
    }

    #[test]
    fn a_relay_pause_is_bounded_whatever_retry_after_says() {
        let now = std::time::Instant::now();
        record_rate_limit("https://pause.example", Some("86400"), now);
        assert!(rate_limit_active(
            "https://pause.example",
            now + RATE_LIMIT_MAX_COOLDOWN - Duration::from_secs(1)
        ));
        assert!(!rate_limit_active(
            "https://pause.example",
            now + RATE_LIMIT_MAX_COOLDOWN
        ));
        record_rate_limit("https://default.example", Some("soon"), now);
        assert!(!rate_limit_active(
            "https://default.example",
            now + RATE_LIMIT_DEFAULT_COOLDOWN
        ));
    }

    /// A machine the relay reports offline (asleep, powered off, no control channel) answers 409
    /// however often it is asked, so the second attempt inside the pause must not reach the wire.
    #[tokio::test]
    async fn offline_gate_refuses_a_repeat_allocation_without_a_request() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        axum::Json(serde_json::json!({ "code": "MACHINE_OFFLINE" })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        for _ in 0..3 {
            let error = allocate_e2e_session(
                &http,
                &DialOrigin::canonical(&origin),
                None,
                "token",
                "sleeping-machine",
                SessionKind::Http,
                establish_deadline(),
            )
            .await
            .unwrap_err();
            // The typed refusal is unchanged: callers already retry later on HOST_UNAVAILABLE.
            assert_eq!(error.code, "HOST_UNAVAILABLE");
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Gating is decided by the stored deadline, so the expiry is asserted without waiting.
        let now = std::time::Instant::now();
        assert!(offline_gate_active(&origin, "sleeping-machine", now));
        assert!(!offline_gate_active(
            &origin,
            "sleeping-machine",
            now + MACHINE_OFFLINE_INITIAL_PAUSE + Duration::from_secs(1)
        ));
        // Another machine behind the same relay is unaffected.
        assert!(!offline_gate_active(&origin, "awake-machine", now));
    }

    /// A replacement dial passes the pause, and several do while a machine is away. Their refusals
    /// say nothing new: if each doubled the pause, it would outlast a short outage by a minute, in
    /// which no request and no probe reaches the machine that is back.
    #[tokio::test]
    async fn a_refusal_during_a_pause_does_not_lengthen_it() {
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({ "code": "MACHINE_OFFLINE" })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let answers_before = *crate::client::RELAY_ANSWERED.borrow();

        for _ in 0..4 {
            allocate_past_offline_pause(
                &http,
                &DialOrigin::canonical(&origin),
                None,
                "token",
                "flapping-machine",
                SessionKind::Http,
                establish_deadline(),
            )
            .await
            .unwrap_err();
        }
        let answers_after = *crate::client::RELAY_ANSWERED.borrow();
        // Each HTTP response from the relay must bump RELAY_ANSWERED so a paused control
        // channel wakes up; concurrent tests may also increment the shared counter.
        assert!(answers_after >= answers_before + 4);
        let now = std::time::Instant::now();
        assert!(offline_gate_active(&origin, "flapping-machine", now));
        assert!(!offline_gate_active(
            &origin,
            "flapping-machine",
            now + MACHINE_OFFLINE_INITIAL_PAUSE
        ));

        clear_machine_offline(&origin, "flapping-machine");
    }

    #[test]
    fn offline_gate_doubles_up_to_the_ceiling() {
        let mut prev = None;
        let mut pauses = Vec::new();
        let mut firsts = Vec::new();
        for _ in 0..6 {
            let (pause, first) = offline_gate_update(prev);
            pauses.push(pause.as_secs());
            firsts.push(first);
            prev = Some(pause);
        }
        assert_eq!(pauses, [5, 10, 20, 40, 60, 60]);
        // Only the refusal that opens a streak is worth a WARN.
        assert_eq!(firsts, [true, false, false, false, false, false]);
    }

    /// A refusal is only ever observed after the previous pause expired, so the streak has to
    /// outlive its own deadline or every retry would restart at the initial pause.
    #[test]
    fn offline_gate_keeps_the_streak_past_its_own_expiry() {
        let origin = "https://offline-streak.example";
        let machine = "streak-machine";
        let t0 = std::time::Instant::now();

        assert_eq!(
            record_machine_offline(origin, machine, t0),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        let after_first = t0 + MACHINE_OFFLINE_INITIAL_PAUSE + Duration::from_secs(1);
        assert!(!offline_gate_active(origin, machine, after_first));
        assert_eq!(
            record_machine_offline(origin, machine, after_first),
            (Duration::from_secs(10), false)
        );
        assert_eq!(
            record_machine_offline(origin, machine, after_first + Duration::from_secs(11)),
            (Duration::from_secs(20), false)
        );
        clear_machine_offline(origin, machine);
        assert_eq!(
            offline_gate_update(None),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
    }

    /// Two outages separated by an idle gap with no allocation at all are two streaks: once the
    /// last pause ended more than the ceiling ago, the next refusal restarts at the initial pause
    /// and WARNs again. Exactly the ceiling after the pause end still continues the streak.
    #[test]
    fn offline_gate_starts_a_new_streak_after_an_idle_gap() {
        let origin = "https://offline-idle-gap.example";
        let machine = "idle-gap-machine";
        let t0 = std::time::Instant::now();

        assert_eq!(
            record_machine_offline(origin, machine, t0),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        // Boundary: exactly MACHINE_OFFLINE_MAX_PAUSE after the pause ended is still the streak.
        let at_ceiling = t0 + MACHINE_OFFLINE_INITIAL_PAUSE + MACHINE_OFFLINE_MAX_PAUSE;
        assert_eq!(
            record_machine_offline(origin, machine, at_ceiling),
            (Duration::from_secs(10), false)
        );
        // One second past the ceiling after that 10 s pause ended: a new streak.
        let past_ceiling = at_ceiling
            + Duration::from_secs(10)
            + MACHINE_OFFLINE_MAX_PAUSE
            + Duration::from_secs(1);
        assert_eq!(
            record_machine_offline(origin, machine, past_ceiling),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        assert!(offline_gate_active(origin, machine, past_ceiling));
        // The new streak doubles from its own start again.
        let retry = past_ceiling + MACHINE_OFFLINE_INITIAL_PAUSE + Duration::from_secs(1);
        assert_eq!(
            record_machine_offline(origin, machine, retry),
            (Duration::from_secs(10), false)
        );
        clear_machine_offline(origin, machine);
    }

    /// Ending an active pause lets the next dial reach the relay without resetting the offline
    /// streak, so another refusal still doubles the pause and stays quiet.
    #[test]
    fn forget_offline_pause_ends_the_pause_without_resetting_the_streak() {
        let origin = "https://forget-offline-pause.example";
        let machine = "forget-pause-machine";
        let t0 = std::time::Instant::now();

        assert_eq!(
            record_machine_offline(origin, machine, t0),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        let after_first = t0 + MACHINE_OFFLINE_INITIAL_PAUSE + Duration::from_secs(1);
        assert_eq!(
            record_machine_offline(origin, machine, after_first),
            (Duration::from_secs(10), false)
        );
        assert!(offline_gate_active(origin, machine, after_first));

        forget_offline_pause(machine);
        let after_forget = std::time::Instant::now();
        assert!(!offline_gate_active(origin, machine, after_forget));
        assert_eq!(
            record_machine_offline(origin, machine, after_forget),
            (Duration::from_secs(20), false)
        );
        clear_machine_offline(origin, machine);
    }

    /// The streak ends when the machine answers again: the pause and its WARN are dropped so the
    /// next outage starts over at the initial pause.
    #[tokio::test]
    async fn offline_gate_is_cleared_by_a_successful_allocation() {
        let (origin, _bodies) = allocation_relay().await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let machine = "recovered-machine";
        // An elapsed pause is exactly what the retry that ends a streak sees. Seeding it in the
        // past keeps the gate open without sleeping out the 5 s window.
        let stale = std::time::Instant::now()
            .checked_sub(MACHINE_OFFLINE_INITIAL_PAUSE + Duration::from_secs(1))
            .expect("the test host has been up for more than six seconds");
        assert_eq!(
            record_machine_offline(&origin, machine, stale),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        assert!(!offline_gate_active(
            &origin,
            machine,
            std::time::Instant::now()
        ));

        let relay = DialOrigin::canonical(&origin);
        allocate_e2e_session(
            &http,
            &relay,
            None,
            "token",
            machine,
            SessionKind::Http,
            establish_deadline(),
        )
        .await
        .unwrap();
        assert!(!MACHINE_OFFLINE_UNTIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&offline_gate_key(&origin, machine)));

        // A fresh outage now opens a new streak instead of continuing the old one.
        assert_eq!(
            record_machine_offline(&origin, machine, stale),
            (MACHINE_OFFLINE_INITIAL_PAUSE, true)
        );
        clear_machine_offline(&origin, machine);
    }

    #[test]
    fn a_reached_mutation_is_never_replayed_and_its_outcome_is_unknown() {
        assert!(may_replay(true, true));
        assert!(may_replay(false, false));
        assert!(!may_replay(false, true));

        let unavailable = || ClientError::local("HOST_UNAVAILABLE");
        let unknown = transport_failure(unavailable(), true, false);
        assert_eq!(unknown.code, "HOST_UNAVAILABLE");
        assert!(unknown.ambiguous);
        // Unsent, idempotent, or answered by the host: nothing is uncertain.
        assert!(!transport_failure(unavailable(), false, false).ambiguous);
        assert!(!transport_failure(unavailable(), true, true).ambiguous);
        let answered = ClientError::local("PAYLOAD_TOO_LARGE");
        assert!(!transport_failure(answered, true, false).ambiguous);
    }

    #[test]
    fn a_websocket_upgrade_auth_refusal_keeps_its_auth_code() {
        let refusal = |status: u16| {
            let response = tungstenite::http::Response::builder()
                .status(status)
                .body(None::<Vec<u8>>)
                .unwrap();
            websocket_upgrade_error(tungstenite::Error::Http(Box::new(response))).code
        };
        assert_eq!(refusal(401), "UNAUTHORIZED");
        assert_eq!(refusal(403), "PERMISSION_DENIED");
        assert_eq!(refusal(502), "HOST_UNAVAILABLE");
        assert_eq!(
            websocket_upgrade_error(tungstenite::Error::ConnectionClosed).code,
            "HOST_UNAVAILABLE"
        );
    }

    #[test]
    fn forget_and_revoke_drop_the_legacy_session_slots() {
        let held = |host: &str, generation: u64| {
            SESSIONS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&(host.to_owned(), generation))
        };
        drop(session_slot("evict-sessions-host", 1));
        drop(session_slot("evict-sessions-other", 1));

        // A revoke of another generation leaves this one alone.
        evict_sessions("evict-sessions-host", Some(2));
        assert!(held("evict-sessions-host", 1));
        evict_sessions("evict-sessions-host", Some(1));
        assert!(!held("evict-sessions-host", 1));

        drop(session_slot("evict-sessions-host", 3));
        evict_sessions("evict-sessions-host", None);
        assert!(!held("evict-sessions-host", 3));
        assert!(held("evict-sessions-other", 1));
        evict_sessions("evict-sessions-other", None);
    }

    /// An attach socket that opens and then never answers the Noise handshake fails after the
    /// handshake bound, not after the caller's whole establishment budget.
    #[tokio::test(start_paused = true)]
    async fn a_silent_attach_peer_fails_the_handshake_within_its_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (held_tx, mut held_rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // Kept open by the test and never answered.
            held_tx.send(socket).await.unwrap();
        });
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let _silent_peer = held_rx.recv().await.unwrap();
        let client_dir = tempfile::tempdir().unwrap();
        let machine_dir = tempfile::tempdir().unwrap();
        let client = ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(
            client_dir.path(),
        )
        .unwrap();
        let machine = ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(
            machine_dir.path(),
        )
        .unwrap();

        let started = tokio::time::Instant::now();
        let error = super::super::attach::attach_handshake(
            socket,
            &client,
            &machine.public_key,
            "machine-silent",
            "session-silent",
            "1",
        )
        .await
        .err()
        .expect("a silent peer never completes the handshake");
        let waited = started.elapsed();

        assert!(matches!(
            error,
            ferryx_remote_core::attach_crypto::AttachError::HandshakeFailed(_)
        ));
        assert!(
            waited >= super::super::attach::ATTACH_HANDSHAKE_TIMEOUT && waited < ESTABLISH_TIMEOUT,
            "waited {waited:?}"
        );
    }

    /// The legacy fallback shares the mux attempt's deadline: once it is spent, establishing
    /// answers TIMEOUT at once and never asks the relay for a session it cannot wait for.
    #[tokio::test]
    async fn a_spent_establishment_deadline_times_out_without_dialing() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: "unused".to_owned(),
            enrollment_epoch: "1".to_owned(),
        };

        let error = establish_stream(
            &http,
            None,
            &origin,
            "token",
            "machine-spent",
            StreamTarget {
                attach: &attach,
                kind: SessionKind::Http,
                display_label: "",
                ssh_host_id: None,
                deadline: tokio::time::Instant::now(),
                scope: CandidateScope::All,
                past_offline_pause: false,
            },
            &[],
        )
        .await
        .err()
        .expect("no budget is left");

        assert_eq!(error.code, "TIMEOUT");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn non_relay_candidate_scope_never_includes_relay() {
        use super::super::inventory::{PublishedOrigin, PublishedOriginKind};
        let now = super::super::direct_wire::unix_now_ms();
        let origins = vec![PublishedOrigin {
            kind: PublishedOriginKind::Lan,
            origin: "http://192.168.1.9:43821".into(),
            observed_at: now,
        }];
        let with_lan = attach_candidates_for_scope(
            Some("scope-test-host"),
            "https://relay.example.com",
            "m1",
            "tok",
            &origins,
            CandidateScope::NonRelayOnly,
        );
        assert_eq!(with_lan.len(), 1);
        assert_eq!(with_lan[0].path, AttachPath::Lan);

        let empty = attach_candidates_for_scope(
            Some("scope-test-host"),
            "https://relay.example.com",
            "m1",
            "tok",
            &[],
            CandidateScope::NonRelayOnly,
        );
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn non_relay_only_establish_without_candidates_never_dials_relay() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/api/v1/attach/session",
            axum::routing::post(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: "unused".to_owned(),
            enrollment_epoch: "1".to_owned(),
        };

        let error = establish_stream_with_path(
            &http,
            None,
            &origin,
            "token",
            "machine-non-relay-only",
            StreamTarget {
                attach: &attach,
                kind: SessionKind::Http,
                display_label: "",
                ssh_host_id: None,
                deadline: establish_deadline(),
                scope: CandidateScope::NonRelayOnly,
                past_offline_pause: false,
            },
            &[],
        )
        .await
        .err()
        .expect("no non-relay candidates exist");

        assert_eq!(error.code, "HOST_UNAVAILABLE");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reused_mux_channel_syncs_disconnected_direct_route_state() {
        use super::super::direct_route::{DirectGuard, RouteState, GLOBAL_DIRECT_ROUTES};

        let host_id = "reused-mux-route-sync-host";
        let key = MuxKey {
            host_id: host_id.to_owned(),
            generation: 1,
        };
        relay_mux::evict_host(host_id);
        GLOBAL_DIRECT_ROUTES.reset(host_id);

        // Seed a live SshForward mux into GLOBAL_RELAY_MUXES.
        let (mux, srv) = ferryx_remote_core::test_support::make_mux_pair().await;
        let seeded = relay_mux::open_lane_channel_with(MuxLane::Interactive, key, || async move {
            Ok((mux, AttachPath::SshForward.into()))
        })
        .await
        .unwrap();
        assert!(matches!(
            seeded,
            OpenChannelOutcome::Stream {
                path: AttachPath::SshForward,
                reused: false,
                ..
            }
        ));

        // Transition GLOBAL_DIRECT_ROUTES to Disconnected (as when a direct QUIC route drops).
        let t0 = std::time::Instant::now();
        let epoch = GLOBAL_DIRECT_ROUTES.begin_attempt(host_id, t0).unwrap();
        assert!(GLOBAL_DIRECT_ROUTES.publish(
            host_id,
            epoch,
            "http://127.0.0.1:43822".into(),
            DirectGuard::default(),
        ));
        GLOBAL_DIRECT_ROUTES.mark_disconnected(host_id, epoch, t0);
        assert_eq!(
            GLOBAL_DIRECT_ROUTES.state(host_id),
            RouteState::Disconnected
        );

        // Opening a reused mux channel must sync GLOBAL_DIRECT_ROUTES to Ssh.
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: "unused".to_owned(),
            enrollment_epoch: "1".to_owned(),
        };
        let target = SecureTarget {
            http: &http,
            host_id,
            generation: 1,
            relay_origin: "https://relay.example.com",
            machine_id: "machine-sync",
            display_label: "sync",
            ssh_host_id: None,
            attach: &attach,
            bearer: "token",
            published_origins: &[],
            session_kind: SessionKind::Http,
        };
        let outcome = open_mux_channel(
            &target,
            MuxLane::Interactive,
            establish_deadline(),
            crate::direct_route::network_epoch(),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            OpenChannelOutcome::Stream {
                path: AttachPath::SshForward,
                reused: true,
                ..
            }
        ));
        assert_eq!(GLOBAL_DIRECT_ROUTES.state(host_id), RouteState::Ssh);

        relay_mux::evict_host(host_id);
        GLOBAL_DIRECT_ROUTES.reset(host_id);
        srv.abort();
    }

    #[test]
    fn direct_only_candidate_scope_keeps_only_verified_direct_route() {
        use super::super::direct_route::{DirectGuard, GLOBAL_DIRECT_ROUTES};
        use super::super::inventory::PublishedOriginKind;

        let host_id = "direct-only-scope-test-host";
        let route = "http://127.0.0.1:43829";
        let epoch = GLOBAL_DIRECT_ROUTES
            .begin_attempt(host_id, std::time::Instant::now())
            .expect("fresh test host");
        assert!(GLOBAL_DIRECT_ROUTES.publish(host_id, epoch, route.into(), DirectGuard::default()));

        let now = super::super::direct_wire::unix_now_ms();
        let published = vec![PublishedOrigin {
            kind: PublishedOriginKind::Lan,
            origin: "http://192.168.1.50:43821".to_owned(),
            observed_at: now,
        }];
        let candidates = attach_candidates_for_scope(
            Some(host_id),
            "https://relay.example.com",
            "m-direct-only",
            "tok",
            &published,
            CandidateScope::DirectOnly,
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, AttachPath::Direct);
        assert_eq!(candidates[0].base_origin, route);

        GLOBAL_DIRECT_ROUTES.reset(host_id);
    }

    /// Upgrades against a mock host that writes `head` and `rest` separately. The pipe holds
    /// exactly `head`, so `rest` cannot be written before the client has read the headers.
    async fn refused_in_two_writes(head: String, rest: &'static str) -> ClientError {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, mut host) = tokio::io::duplex(head.len());
        let serve = async move {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert_ne!(host.read_buf(&mut request).await.unwrap(), 0);
            }
            host.write_all(head.as_bytes()).await.unwrap();
            host.flush().await.unwrap();
            host.write_all(rest.as_bytes()).await.unwrap();
            host.flush().await.unwrap();
        };
        let upgrade = upgrade_websocket(
            "ws://localhost/api/v1/terminal/s"
                .into_client_request()
                .unwrap(),
            MaybeTlsStream::Plain(PairedStream::Tunnel(client)),
            WebSocketConfig::default(),
        );
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(upgrade, serve)
        })
        .await
        .expect("the refusal ends the upgrade");
        websocket_upgrade_error(result.err().expect("the host refuses"))
    }

    #[tokio::test]
    async fn a_refusal_split_from_its_headers_keeps_its_code_holder_and_takeover() {
        const BODY: &str = r#"{"code":"CONTROL_CONFLICT","message":"CONTROL_CONFLICT","details":{"holder":"Studio","takeover":true}}"#;
        let head = |length: usize| {
            format!("HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n")
        };
        let refusal = refused_in_two_writes(head(BODY.len()), BODY).await;
        assert_eq!(refusal.code, "CONTROL_CONFLICT");
        let details = refusal.machine_error.unwrap().details;
        assert_eq!(details.get("holder"), Some(&serde_json::json!("Studio")));
        assert_eq!(details.get("takeover"), Some(&serde_json::json!(true)));

        // An older host's plain refusal keeps its code the same way.
        let plain = "CONTROL_CONFLICT\nStudio";
        let refusal = refused_in_two_writes(head(plain.len()), plain).await;
        assert_eq!(refusal.code, "CONTROL_CONFLICT");

        // A connection that ends inside the body reports the refusal without inventing a code.
        let refusal = refused_in_two_writes(head(BODY.len()), &BODY[..20]).await;
        assert_eq!(refusal.code, "PAIRED_HOST_REMOTE_ERROR");
    }

    /// The handshake reads past the 101 when the host's first frame follows it at once.
    #[tokio::test]
    async fn a_frame_sent_with_the_upgrade_response_reaches_the_socket() {
        use futures_util::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let request = "ws://localhost/api/v1/terminal/s"
            .into_client_request()
            .unwrap();
        let accept = tungstenite::handshake::derive_accept_key(
            request.headers()["sec-websocket-key"].as_bytes(),
        );
        let (client, mut host) = tokio::io::duplex(4096);
        let serve = async move {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert_ne!(host.read_buf(&mut request).await.unwrap(), 0);
            }
            let mut reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: {accept}\r\n\r\n"
            )
            .into_bytes();
            reply.extend_from_slice(b"\x81\x02hi");
            host.write_all(&reply).await.unwrap();
            host
        };
        let (result, _host) = tokio::join!(
            upgrade_websocket(request, client, WebSocketConfig::default()),
            serve
        );
        let (mut socket, _) = result.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame, tungstenite::Message::text("hi"));
    }

    #[test]
    fn websocket_upgrade_error_preserves_machine_refusals_like_capacity_exceeded() {
        let body = serde_json::json!({
            "error": {
                "code": "CAPACITY_EXCEEDED",
                "message": "replay budget exceeded",
                "retryable": false,
                "requestId": "req-1",
                "details": {}
            }
        })
        .to_string()
        .into_bytes();
        let response = tungstenite::http::Response::builder()
            .status(400)
            .header("content-type", "application/json")
            .body(Some(body))
            .unwrap();
        let mapped = websocket_upgrade_error(tungstenite::Error::Http(Box::new(response)));
        assert_eq!(mapped.code, "CAPACITY_EXCEEDED");
        assert!(mapped.machine_error.is_some());
    }

    /// A caller that gives up during the home attempt pauses the home, a direct path that wins the
    /// race does not.
    #[tokio::test]
    async fn an_unfinished_home_attempt_pauses_the_home_unless_another_path_won() {
        let directory = tempfile::tempdir().unwrap();
        for (machine, won) in [("given-up", false), ("overtaken", true)] {
            let relay = "https://unfinished-attempt.example";
            let host_id = format!("{relay}/host/{machine}");
            let home = HomeRelay {
                home_origin: "https://node-1.unfinished-attempt.example".into(),
                route_epoch: 1,
            };
            home_route::open(directory.path(), &host_id);
            home_route::learn(&host_id, Some(home.clone())).await;
            let overtaken = Arc::new(AtomicBool::new(false));
            let mut leg = Box::pin(over_relay(
                Some(&host_id),
                relay,
                Some(Arc::clone(&overtaken)),
                |_| std::future::pending::<Result<(), ClientError>>(),
            ));
            assert!(futures_util::poll!(&mut leg).is_pending());
            overtaken.store(won, Ordering::SeqCst);
            drop(leg);
            let dialed = home_route::dial_origin(Some(&host_id), relay).home;
            assert_eq!(dialed, won.then_some(home), "{machine}");
        }
    }

    /// During a pause every dial depends on the canonical relay. When that fails too, the next dial
    /// tries the home again instead of waiting for the end of the pause.
    #[tokio::test]
    async fn a_canonical_relay_out_of_reach_ends_the_pause_of_the_home() {
        let directory = tempfile::tempdir().unwrap();
        for (machine, answer, overtaken, ends) in [
            ("unreachable", Some("HOST_UNAVAILABLE"), false, true),
            ("timeout", Some("TIMEOUT"), false, true),
            ("bad-gateway", Some("PAIRED_HOST_REMOTE_ERROR"), false, true),
            ("given-up", None, false, true),
            ("overtaken", None, true, false),
            ("suspended", Some("REMOTE_SUSPENDED"), false, false),
        ] {
            let relay = "https://ended-pause.example";
            let host_id = format!("{relay}/host/{machine}");
            let home = HomeRelay {
                home_origin: "https://node-1.ended-pause.example".into(),
                route_epoch: 1,
            };
            home_route::open(directory.path(), &host_id);
            home_route::learn(&host_id, Some(home.clone())).await;
            let dialed = || home_route::dial_origin(Some(&host_id), relay).home;

            let first = over_relay(Some(&host_id), relay, None, |dial| async move {
                match dial.home {
                    Some(_) => Err(ClientError::local("HOST_UNAVAILABLE")),
                    None => Ok(()),
                }
            });
            assert_eq!(first.await.unwrap(), ((), None));
            assert_eq!(dialed(), None, "{machine}");

            let overtaken = Arc::new(AtomicBool::new(overtaken));
            let leg = over_relay(Some(&host_id), relay, Some(overtaken), |_| async move {
                match answer {
                    Some(code) => Err::<(), _>(ClientError::local(code)),
                    None => std::future::pending().await,
                }
            });
            let mut leg = Box::pin(leg);
            assert_eq!(futures_util::poll!(&mut leg).is_ready(), answer.is_some());
            drop(leg);
            assert_eq!(dialed(), ends.then_some(home), "{machine}");
        }
    }

    #[test]
    fn terminal_mux_errors_never_attempt_legacy_fallback_while_transport_errors_do() {
        for terminal in [
            "RATE_LIMITED",
            "UNAUTHORIZED",
            "PERMISSION_DENIED",
            "E2E_UNSUPPORTED",
            "REPAIR_REQUIRED",
            "PAIRED_HOST_WRONG_MACHINE",
            "REMOTE_SUSPENDED",
            "CAPACITY_EXCEEDED",
        ] {
            assert!(
                is_terminal_mux_error(terminal),
                "{terminal} must not dial legacy fallback"
            );
        }
        for recoverable in ["TIMEOUT", "HOST_UNAVAILABLE"] {
            assert!(
                !is_terminal_mux_error(recoverable),
                "{recoverable} must be eligible for legacy fallback"
            );
        }
    }

    #[tokio::test]
    async fn mux_http_request_probes_silent_mux_quickly_and_preserves_healthy_slow_endpoint() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use ferryx_foundation::attach_identity::AttachIdentity;
        use ferryx_remote_core::attach_crypto::AttachInitiator;
        use ferryx_remote_core::relay_mux::{RelayMuxClient, RELAY_MUX_HELLO, RELAY_MUX_HELLO_OK};
        use ferryx_remote_core::session_transport::{
            establish_session, serve_secure_gateway, SessionTransport,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let gen_identity = || {
            let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
            AttachIdentity {
                public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
                private_key: STANDARD.encode(secret.to_bytes()),
            }
        };

        // 1. Silent half-open mux: probe_delay triggers Ping; no Pong -> marked dead rapidly.
        {
            let machine = gen_identity();
            let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let server_task = tokio::spawn({
                let machine = machine.clone();
                async move {
                    let SessionTransport::Attached { mut secure, .. } =
                        establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| {
                            true
                        })
                        .await
                        .unwrap()
                    else {
                        panic!("expected attached")
                    };
                    let hello = secure.recv_frame().await.unwrap();
                    assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
                    secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
                    std::future::pending::<()>().await;
                }
            });
            let init =
                AttachInitiator::new(&dev_secret.to_bytes(), &machine.public_key, "m1", "s1", "1")
                    .unwrap();
            let (client_secure, _) = init.connect(client_io).await.unwrap();
            let mux = RelayMuxClient::handshake(
                client_secure,
                Duration::from_secs(30),
                Duration::from_millis(240),
            )
            .await
            .unwrap();
            let mut stream = mux.open_stream().unwrap();

            let err = tokio::time::timeout(
                Duration::from_secs(2),
                mux_http_request_with_probe_delay(
                    &mut stream,
                    "GET",
                    "/api/v1/capabilities",
                    &[],
                    None,
                    4096,
                    Duration::from_millis(30),
                ),
            )
            .await
            .expect("silent mux request must end via reprobe grace, not 30s/45s silence")
            .unwrap_err();
            assert_eq!(err.0.code, "HOST_UNAVAILABLE");
            assert!(
                !mux.is_live(),
                "silent mux must be marked dead for eviction"
            );
            server_task.abort();
        }

        // 2. Healthy mux with a slow HTTP endpoint (e.g. long-poll): Ping gets Pong, so the
        // request waits cleanly and succeeds without evicting the mux.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let gw_addr = listener.local_addr().unwrap();
            let gw_task = tokio::spawn(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut req = vec![0u8; 1024];
                    let _ = s.read(&mut req).await;
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
            });

            let machine = gen_identity();
            let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let server_task = tokio::spawn({
                let machine = machine.clone();
                async move {
                    let SessionTransport::Attached { secure, .. } =
                        establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| {
                            true
                        })
                        .await
                        .unwrap()
                    else {
                        panic!("expected attached")
                    };
                    let _ = serve_secure_gateway(secure, move || async move {
                        tokio::net::TcpStream::connect(gw_addr).await
                    })
                    .await;
                }
            });
            let init =
                AttachInitiator::new(&dev_secret.to_bytes(), &machine.public_key, "m1", "s1", "1")
                    .unwrap();
            let (client_secure, _) = init.connect(client_io).await.unwrap();
            let mux = RelayMuxClient::handshake(
                client_secure,
                Duration::from_secs(30),
                Duration::from_millis(240),
            )
            .await
            .unwrap();
            let mut stream = mux.open_stream().unwrap();

            let resp = tokio::time::timeout(
                Duration::from_secs(3),
                mux_http_request_with_probe_delay(
                    &mut stream,
                    "GET",
                    "/api/v1/layout",
                    &[],
                    None,
                    4096,
                    Duration::from_millis(30),
                ),
            )
            .await
            .expect("slow endpoint on healthy mux completes")
            .expect("healthy mux returns 200 OK");
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, b"ok");
            assert!(mux.is_live(), "healthy mux must remain live after Pong");
            server_task.abort();
            gw_task.abort();
        }
    }

    #[tokio::test]
    async fn open_secure_websocket_falls_back_to_legacy_tunnel_when_mux_channel_fails() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use ferryx_foundation::attach_identity::AttachIdentity;
        use ferryx_remote_core::relay_mux::{
            decode_mux_frame, encode_mux_frame, MuxKind, RelayMuxClient, RELAY_MUX_HELLO,
            RELAY_MUX_HELLO_OK,
        };
        use ferryx_remote_core::session_transport::{
            establish_session, serve_secure_gateway, SessionTransport,
        };
        use futures_util::{SinkExt, StreamExt};

        let host_id = "ws-legacy-fallback-host";
        let machine_id = "machine-ws-legacy-fallback";
        relay_mux::evict_host(host_id);
        super::super::direct_route::GLOBAL_DIRECT_ROUTES.reset(host_id);

        // Local gateway that accepts a WebSocket upgrade and sends one greeting frame.
        let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = gw_listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await {
                        let _ = ws
                            .send(tungstenite::Message::Text("legacy-ws-ok".into()))
                            .await;
                        let _ = ws.close(None).await;
                    }
                });
            }
        });

        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let machine_identity = AttachIdentity {
            public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
            private_key: STANDARD.encode(secret.to_bytes()),
        };

        // Seed a live mux whose server immediately closes any opened channel (simulating a
        // broken mux channel while Ping/Pong stays alive, forcing fallback past the mux).
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let broken_mux_server = tokio::spawn({
            let machine_identity = machine_identity.clone();
            async move {
                let SessionTransport::Attached { mut secure, .. } = establish_session(
                    server_io,
                    true,
                    Some(&machine_identity),
                    machine_id,
                    "seeded-broken-mux",
                    "1",
                    |_| true,
                )
                .await
                .unwrap() else {
                    panic!("expected attached");
                };
                assert_eq!(
                    secure.recv_frame().await.unwrap().as_slice(),
                    RELAY_MUX_HELLO
                );
                secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
                while let Ok(frame) = secure.recv_frame().await {
                    if let Some((ch, kind, _)) = decode_mux_frame(&frame) {
                        if kind == MuxKind::Open {
                            let _ = secure
                                .send_frame(&encode_mux_frame(ch, MuxKind::Close, &[]))
                                .await;
                        }
                    }
                }
            }
        });
        let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let init = ferryx_remote_core::attach_crypto::AttachInitiator::new(
            &dev_secret.to_bytes(),
            &machine_identity.public_key,
            machine_id,
            "seeded-broken-mux",
            "1",
        )
        .unwrap();
        let (client_secure, _) = init.connect(client_io).await.unwrap();
        let broken_mux = RelayMuxClient::handshake(
            client_secure,
            Duration::from_secs(30),
            Duration::from_secs(90),
        )
        .await
        .unwrap();
        let _ = relay_mux::open_lane_channel_with(
            MuxLane::Interactive,
            MuxKey {
                host_id: host_id.to_owned(),
                generation: 1,
            },
            move || async move { Ok((broken_mux, AttachPath::Relay.into())) },
        )
        .await
        .unwrap();

        // Local Axum relay serving allocation + `/tunnel/opaque/{session}` backed by `gw_addr`.
        let relay_allocs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let alloc_counter = Arc::clone(&relay_allocs);
        let relay_identity = Arc::new(machine_identity.clone());
        let app = axum::Router::new()
            .route(
                "/api/v1/attach/session",
                axum::routing::post(move || {
                    let n = alloc_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    async move {
                        axum::Json(serde_json::json!({
                            "sessionId": format!("legacy-ws-session-{n}"),
                            "machineId": machine_id,
                            "opaque": true,
                        }))
                    }
                }),
            )
            .route(
                "/tunnel/opaque/{session_id}",
                axum::routing::get(
                    move |axum::extract::Path(session_id): axum::extract::Path<String>,
                          ws: axum::extract::ws::WebSocketUpgrade| {
                        let identity = Arc::clone(&relay_identity);
                        async move {
                            ws.on_upgrade(move |socket| async move {
                                let adapter =
                                    ferryx_remote_core::axum_ws::AxumWebSocketStream::new(socket);
                                let Ok(SessionTransport::Attached { secure, .. }) =
                                    establish_session(
                                        adapter,
                                        true,
                                        Some(&identity),
                                        machine_id,
                                        &session_id,
                                        "1",
                                        |_| true,
                                    )
                                    .await
                                else {
                                    return;
                                };
                                let _ = serve_secure_gateway(secure, move || async move {
                                    tokio::net::TcpStream::connect(gw_addr).await
                                })
                                .await;
                            })
                        }
                    },
                ),
            );
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin = format!("http://{}", relay_listener.local_addr().unwrap());
        let relay_task = tokio::spawn(async move { axum::serve(relay_listener, app).await });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: machine_identity.public_key.clone(),
            enrollment_epoch: "1".to_owned(),
        };
        let target = SecureTarget {
            http: &http,
            host_id,
            generation: 1,
            relay_origin: &relay_origin,
            machine_id,
            display_label: "ws-fallback",
            ssh_host_id: None,
            attach: &attach,
            bearer: "token",
            published_origins: &[],
            session_kind: SessionKind::Http,
        };

        let (mut socket, path) = open_secure_websocket_with_path(
            &target,
            "/api/v1/ws",
            None,
            WebSocketConfig::default(),
        )
        .await
        .expect("websocket must fall back to legacy E2E tunnel when mux channel closes");
        assert_eq!(path, AttachPath::Relay);
        assert!(
            relay_allocs.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "legacy tunnel fallback must allocate a relay session"
        );
        let msg = socket.next().await.unwrap().unwrap();
        assert_eq!(msg.into_text().unwrap(), "legacy-ws-ok");

        relay_mux::evict_host(host_id);
        super::super::direct_route::GLOBAL_DIRECT_ROUTES.reset(host_id);
        broken_mux_server.abort();
        relay_task.abort();
        gw_task.abort();
    }

    #[test]
    fn secure_target_stream_target_preserves_ssh_fields() {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: "pub-key".to_owned(),
            enrollment_epoch: "1".to_owned(),
        };
        let target = SecureTarget {
            http: &http,
            host_id: "host-stream-target",
            generation: 7,
            relay_origin: "https://relay.example.com",
            machine_id: "machine-stream-target",
            display_label: "Workstation",
            ssh_host_id: Some("ssh-workstation"),
            attach: &attach,
            bearer: "token",
            published_origins: &[],
            session_kind: SessionKind::Http,
        };
        let deadline = establish_deadline();
        let stream = target.stream_target(SessionKind::Http, deadline, CandidateScope::All);
        assert_eq!(stream.display_label, "Workstation");
        assert_eq!(stream.ssh_host_id, Some("ssh-workstation"));
        assert_eq!(stream.kind, SessionKind::Http);
        assert_eq!(stream.scope, CandidateScope::All);
        assert!(!stream.past_offline_pause);
    }

    #[tokio::test]
    async fn promote_mux_to_direct_for_path_promotes_bulk_lane_for_bulk_routes() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use ferryx_foundation::attach_identity::AttachIdentity;
        use ferryx_remote_core::resume_pipe::ResumeOwner;
        use ferryx_remote_core::session_transport::{
            establish_session, serve_resumable_gateway, SessionTransport,
        };

        let host_id = "bulk-direct-promote-test-host";
        let machine_id = "machine-bulk-direct-promote";
        relay_mux::evict_host(host_id);
        super::super::direct_route::GLOBAL_DIRECT_ROUTES.reset(host_id);

        // Seed a live Relay mux on the Bulk lane (and none on Interactive).
        let (bulk_relay, bulk_relay_srv) = ferryx_remote_core::test_support::make_mux_pair().await;
        let _ = relay_mux::open_lane_channel_with(
            MuxLane::Bulk,
            MuxKey {
                host_id: host_id.to_owned(),
                generation: 1,
            },
            move || async move { Ok((bulk_relay, AttachPath::Relay.into())) },
        )
        .await
        .unwrap();
        assert_eq!(
            relay_mux::active_path_in_lane(MuxLane::Bulk, host_id),
            Some(AttachPath::Relay)
        );

        // Serve a local direct `/api/v1/attach` endpoint accepting resumable/plain mux handshakes.
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let machine_identity = Arc::new(AttachIdentity {
            public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
            private_key: STANDARD.encode(secret.to_bytes()),
        });
        let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let direct_app = axum::Router::new().route(
            "/api/v1/attach",
            axum::routing::get({
                let identity = Arc::clone(&machine_identity);
                move |ws: axum::extract::ws::WebSocketUpgrade| {
                    let identity = Arc::clone(&identity);
                    async move {
                        ws.on_upgrade(move |socket| async move {
                            let adapter =
                                ferryx_remote_core::axum_ws::AxumWebSocketStream::new(socket);
                            let Ok(SessionTransport::Attached { secure, device_key }) =
                                establish_session(
                                    adapter,
                                    true,
                                    Some(&identity),
                                    machine_id,
                                    super::super::attach::DIRECT_ATTACH_SESSION_ID,
                                    "1",
                                    |_| true,
                                )
                                .await
                            else {
                                return;
                            };
                            let owner = ResumeOwner {
                                device_key,
                                enrollment_epoch: "1".to_owned(),
                            };
                            let _ = serve_resumable_gateway(secure, owner, move || async move {
                                tokio::net::TcpStream::connect(gw_addr).await
                            })
                            .await;
                        })
                    }
                }
            }),
        );
        let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_origin = format!("http://{}", direct_listener.local_addr().unwrap());
        let direct_task =
            tokio::spawn(async move { axum::serve(direct_listener, direct_app).await });

        // Publish the direct route so `clear_promote_backoff_for` opens the promotion window.
        let now = std::time::Instant::now();
        let epoch = super::super::direct_route::GLOBAL_DIRECT_ROUTES
            .begin_attempt(host_id, now)
            .unwrap();
        assert!(super::super::direct_route::GLOBAL_DIRECT_ROUTES.publish(
            host_id,
            epoch,
            direct_origin,
            super::super::direct_route::DirectGuard::default(),
        ));

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attach = HostAttach {
            machine_attach_public_key: machine_identity.public_key.clone(),
            enrollment_epoch: "1".to_owned(),
        };
        let target = SecureTarget {
            http: &http,
            host_id,
            generation: 1,
            relay_origin: "https://relay.invalid",
            machine_id,
            display_label: "bulk-host",
            ssh_host_id: None,
            attach: &attach,
            bearer: "token",
            published_origins: &[],
            session_kind: SessionKind::Http,
        };

        assert!(
            promote_mux_to_direct_for_path(&target, "/api/v1/exec/stream").await,
            "bulk stream path must promote the Bulk lane onto Direct"
        );
        assert_eq!(
            relay_mux::active_path_in_lane(MuxLane::Bulk, host_id),
            Some(AttachPath::Direct)
        );
        assert_eq!(
            relay_mux::active_path_in_lane(MuxLane::Interactive, host_id),
            None
        );

        relay_mux::evict_host(host_id);
        super::super::direct_route::GLOBAL_DIRECT_ROUTES.reset(host_id);
        bulk_relay_srv.abort();
        direct_task.abort();
        drop(gw_listener);
    }
}
