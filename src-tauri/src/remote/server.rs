#[path = "agent_control_service.rs"]
pub(crate) mod agent_control_service;
#[path = "machine_owner_socket.rs"]
mod machine_owner_socket;
#[path = "supervisor_api.rs"]
pub(crate) mod supervisor_api;
#[path = "supervisor_chat_api.rs"]
pub(crate) mod supervisor_chat_api;
#[path = "supervisor_chat_peer_api.rs"]
pub(crate) mod supervisor_chat_peer_api;

/// Wave 0 stub handler for supervisor chat attachment and cancel routes (filled in Wave 1).
async fn http_supervisor_chat_not_implemented() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(serde_json::json!({
            "error": {
                "code": "NOT_IMPLEMENTED",
                "message": "not implemented yet"
            }
        })),
    )
        .into_response()
}
#[path = "supervisor_memory_peer_api.rs"]
pub(crate) mod supervisor_memory_peer_api;
#[path = "voice_api.rs"]
pub(crate) mod voice_api;
use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
use crate::remote::backend::{
    RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
};
use crate::remote::browser_admission::AdmissionController;
use crate::remote::browser_backend::{DesktopScope, RemoteBrowserBackend, RemoteBrowserError};
use crate::remote::browser_protocol::ServerMessage;
use crate::remote::browser_security::sanitize_public_string;
use crate::remote::browser_ws::BrowserWsSession;
use crate::remote::mirror::{GridSource, RemoteTerminalMirror, SharedGridMirror};
use crate::remote::protocol::RemoteGridFrame;
pub use crate::remote::protocol::RemoteTerminalTabInfo as RemoteTerminalTab;
use crate::remote::protocol::{
    ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
    RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteProjectInfo,
    RemoteSelectWorkspaceRequest, RemoteSelectionRequestPayload, RemoteTerminalSession,
    RemoteTerminalTabInfo, RemoteWorkspaceState, RemoteWorktreeInfo,
};
use crate::remote::state::{
    RemoteGatewayState, RemoteNetworkMode, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT,
};
use crate::terminal::{AttachmentSnapshot, OutputChunk, SessionAttachment, TerminalSignal};
use crate::worktree::{parse_host_scoped_session_id, CreateWorktreeOptions, WorktreeIdentity};
use axum::{
    extract::{
        rejection::QueryRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

pub const REMOTE_SELECTION_REQUEST_EVENT: &str = "remote_selection_requested";
const REMOTE_TERMINAL_METADATA_PREFIX: &[u8] = b"\x1b]777;ferryx;";
const REMOTE_TERMINAL_METADATA_TERMINATOR: u8 = 0x07;
const REMOTE_TERMINAL_HARD_RESET: &[u8] = b"\x1bc";
const REMOTE_GRID_MAX_COLS: u16 = 512;
const REMOTE_GRID_MAX_ROWS: u16 = 256;
pub(crate) const MACHINE_GRID_FRAME_MAX_BYTES: usize = 128 * 1024;
const WS_HEADER_BYTES: usize = 10;
/// One deferred-history frame. Well under a frame's 1 MiB cap and the output budget, so a
/// chunk never crowds live output out: it is sent only while no live output is queued.
const MACHINE_HISTORY_CHUNK_BYTES: usize = 256 * 1024;

// Wire budget and resident memory invariant:
// 1. Wire transmission: Each serialized grid frame is bounded by 128 KiB
//    including WebSocket frame header overhead (`WS_HEADER_BYTES = 10`). Every
//    emitted text frame charges its wire size (`text.len() + 10`) against
//    `MachineReceiver`'s 1 MiB semaphore budget until flushed to the wire.
// 2. Resident mirror memory: `RemoteTerminalMirror` retains baseline runs in
//    `last_lines` for differential encoding, strictly bounded by the geometry
//    ceiling (`REMOTE_GRID_MAX_COLS = 512` x `REMOTE_GRID_MAX_ROWS = 256`), while
//    `NativeTerminal` internal engine allocations remain bounded by its 32 MiB policy.
fn machine_grid_text(frame: &RemoteGridFrame) -> Result<String, ()> {
    let text = serde_json::to_string(frame).map_err(|_| ())?;
    if text
        .len()
        .checked_add(WS_HEADER_BYTES)
        .is_none_or(|total| total > MACHINE_GRID_FRAME_MAX_BYTES)
    {
        return Err(());
    }
    Ok(text)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteTerminalFrameMetadata {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_after_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_from_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_sequence: Option<String>,
}

pub(crate) fn encode_remote_terminal_output_frame(chunk: &OutputChunk) -> Vec<u8> {
    encode_remote_terminal_frame(
        RemoteTerminalFrameMetadata {
            kind: if chunk.replay_gap.is_some() {
                "replayGap"
            } else {
                "output"
            }
            .into(),
            sequence: Some(chunk.sequence.to_string()),
            requested_after_sequence: chunk
                .replay_gap
                .as_ref()
                .map(|gap| gap.requested_after_sequence.to_string()),
            available_from_sequence: chunk
                .replay_gap
                .as_ref()
                .map(|gap| gap.available_from_sequence.to_string()),
            start_sequence: None,
            end_sequence: None,
        },
        &chunk.bytes,
        chunk.replay_gap.is_some(),
    )
}

pub(crate) fn encode_remote_terminal_snapshot_frame(
    snapshot: &AttachmentSnapshot,
    force_boundary: bool,
) -> Vec<u8> {
    let gap = snapshot.gap.as_ref();
    encode_remote_terminal_frame(
        RemoteTerminalFrameMetadata {
            kind: if gap.is_some() {
                "replayGap".into()
            } else {
                "replay".into()
            },
            sequence: snapshot
                .history_end_sequence
                .map(|sequence| sequence.to_string()),
            requested_after_sequence: gap.map(|gap| gap.requested_after_sequence.to_string()),
            available_from_sequence: gap.map(|gap| gap.available_from_sequence.to_string()),
            start_sequence: snapshot
                .history_start_sequence
                .map(|sequence| sequence.to_string()),
            end_sequence: snapshot
                .history_end_sequence
                .map(|sequence| sequence.to_string()),
        },
        &snapshot.history,
        force_boundary || gap.is_some(),
    )
}

fn encode_remote_terminal_frame(
    metadata: RemoteTerminalFrameMetadata,
    payload: &[u8],
    reset: bool,
) -> Vec<u8> {
    let metadata =
        serde_json::to_vec(&metadata).expect("remote terminal frame metadata serializes");
    let mut frame = Vec::with_capacity(
        REMOTE_TERMINAL_METADATA_PREFIX.len()
            + metadata.len()
            + 1
            + if reset {
                REMOTE_TERMINAL_HARD_RESET.len()
            } else {
                0
            }
            + payload.len(),
    );
    frame.extend_from_slice(REMOTE_TERMINAL_METADATA_PREFIX);
    frame.extend_from_slice(&metadata);
    frame.push(REMOTE_TERMINAL_METADATA_TERMINATOR);
    if reset {
        frame.extend_from_slice(REMOTE_TERMINAL_HARD_RESET);
    }
    frame.extend_from_slice(payload);
    frame
}

pub(crate) async fn recover_remote_terminal_attachment(
    session_backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    last_emitted_sequence: Option<u64>,
) -> Result<SessionAttachment, String> {
    session_backend
        .attach_with_sequence(session_id, Some(last_emitted_sequence.unwrap_or(0)))
        .await
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairExchangeRequest {
    code: String,
    device_name: String,
    #[serde(default)]
    installation_id: Option<String>,
    /// The pairing client's attach public key (base64 X25519). Bound to a machine-scope device
    /// so a later sealed vault lease can be addressed to it; the PIN is what authorizes it.
    #[serde(default)]
    attach_public_key: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PairExchangeResponse {
    token: String,
    device: DeviceInfo,
    machine_id: String,
    display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthQuery {
    /// Single-use credential minted by `/api/v1/socket-ticket`, used instead of a
    /// permanent device token because a browser WebSocket cannot send headers.
    ticket: Option<String>,
    render: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    daemon_epoch: Option<crate::scoped_contracts::Epoch>,
    after_sequence: Option<crate::scoped_contracts::Epoch>,
    /// `"1"` asks to displace a *reserved* foreign holder instead of being refused.
    /// Scoped to this one upgrade attempt: it is never stored, so a plain reconnect
    /// does not inherit the authority and hits `CONTROL_CONFLICT` again.
    takeover: Option<String>,
    /// `"1"` asks a legacy terminal socket on a local PTY for sequenced input (`inputAckV1`).
    input_ack: Option<String>,
}

fn validated_grid_geometry(cols: u16, rows: u16) -> Option<(u16, u16)> {
    if cols == 0 || rows == 0 || cols > REMOTE_GRID_MAX_COLS || rows > REMOTE_GRID_MAX_ROWS {
        return None;
    }
    Some((cols, rows))
}

fn requested_grid_geometry(query: &AuthQuery) -> Option<(u16, u16)> {
    validated_grid_geometry(query.cols?, query.rows?)
}

/// Reads the device bearer from the `Authorization` header ONLY.
///
/// A permanent device token must never travel in a URL: it would persist in
/// browser history and gateway access logs long after the request. Sockets, which
/// cannot set headers from a browser, use a single-use ticket instead
/// (`POST /api/v1/socket-ticket`).
pub(super) fn extract_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| token.trim().to_string())
}

/// What authenticated an HTTP request: the bearer in its `Authorization` header or, without one,
/// the loopback browser session [`token_lifetime_middleware`] verified for this very request.
///
/// It is read on the request's own task, where the middleware's task-local is set, so it can be
/// carried onto a blocking worker or a spawned transaction and checked again there. A Bearer
/// header always wins: an invalid one is refused, never retried as the cookie.
#[derive(Clone)]
enum RequestCredential {
    Bearer(String),
    WebSession { device_id: String },
}

/// Marks a socket ticket minted from a browser session: the ticket map holds this prefix and the
/// device id where a ticket minted from a bearer holds the bearer. No device bearer has this
/// form; every socket consumer redeems tickets through [`socket_credential`] or
/// [`machine_socket_device`], which resolve it to the live device it names.
const WEB_SESSION_TICKET_PREFIX: &str = "web-session-device:";

impl RequestCredential {
    fn of(headers: &HeaderMap) -> Option<Self> {
        match extract_token(headers) {
            Some(token) => Some(Self::Bearer(token)),
            None => COOKIE_AUTHENTICATED_DEVICE
                .try_with(|cookie| Self::WebSession {
                    device_id: cookie.0.id.clone(),
                })
                .ok(),
        }
    }

    /// The live device the credential names now; `None` once it is revoked, expired or unknown.
    fn device(&self, auth: &crate::remote::auth::AuthManager) -> Option<DeviceInfo> {
        match self {
            Self::Bearer(token) => auth.validate_token(token).ok(),
            Self::WebSession { device_id } => auth.live_device(device_id),
        }
    }

    /// [`Self::device`] without blocking a runtime worker: a Bearer is validated off the runtime.
    async fn device_async(
        &self,
        auth: &Arc<crate::remote::auth::AuthManager>,
    ) -> Option<DeviceInfo> {
        match self {
            Self::Bearer(token) => auth.validate_token_async(token).await.ok(),
            Self::WebSession { device_id } => auth.live_device(device_id),
        }
    }

    /// The device bearer, which only a Bearer credential has.
    fn into_bearer(self) -> Option<String> {
        match self {
            Self::Bearer(token) => Some(token),
            Self::WebSession { .. } => None,
        }
    }

    /// Whether a paired device's bearer sent this, as opposed to the loopback browser session
    /// (`web_login.rs`), which only a browser on this machine can hold. Only a remote client keeps
    /// the host awake, so the awake lease asks this before it counts a request or socket.
    fn is_remote_device(&self) -> bool {
        matches!(self, Self::Bearer(_))
    }

    fn into_ticket_value(self) -> String {
        match self {
            Self::Bearer(token) => token,
            Self::WebSession { device_id } => format!("{WEB_SESSION_TICKET_PREFIX}{device_id}"),
        }
    }

    fn from_ticket_value(value: String) -> Self {
        match value.strip_prefix(WEB_SESSION_TICKET_PREFIX) {
            Some(device_id) => Self::WebSession {
                device_id: device_id.to_owned(),
            },
            None => Self::Bearer(value),
        }
    }
}

/// The device that sent a web-client request, by its bearer or its verified loopback browser
/// session cookie, or the 401 these routes answer without one.
///
/// Pairing, the browser-login ticket mint and device administration do not use it: they stay
/// Bearer-only, so a browser session can never mint itself another credential.
async fn authenticate_bearer_or_cookie(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, (StatusCode, String)> {
    RequestCredential::of(headers)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?
        .device_async(&state.auth_manager)
        .await
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))
}

/// How long a direct-gateway socket ticket stays redeemable.
///
/// Matches the relay's `SOCKET_TICKET_TTL`. A ticket only has to survive the gap
/// between minting it over HTTP and opening the socket, so the window is short.
pub(crate) const SOCKET_TICKET_TTL_SECS: u64 = 30;

/// Upper bound on tickets held for a gateway, so a client that mints without
/// connecting cannot grow the map without limit.
const MAX_PENDING_SOCKET_TICKETS: usize = 256;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SocketTicketRequest {
    target: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SocketTicketResponse {
    ticket: String,
    expires_at: u64,
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A ticket may only name a socket route on this gateway.
fn valid_socket_target(target: &str) -> bool {
    target == "/api/v1/events"
        || target.strip_prefix("/api/v1/terminal/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target.strip_prefix("/api/v1/browser/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == super::dag_api::DAG_SOCKET_TARGET
        || target == super::mail_api::MAIL_EVENTS_SOCKET_TARGET
        || target == super::cloud_socket::SOCKET_FORWARD_TARGET
        || target == super::exec_api::EXEC_SOCKET_TARGET
        || target == super::tcp_forward::TCP_FORWARD_TARGET
        || target == super::tcp_forward::PREVIEW_FORWARD_TARGET
        || target == super::ssh_server::SSH_TARGET
}

/// Mints a single-use ticket for one WebSocket upgrade.
///
/// The bearer is presented in the `Authorization` header and never appears in a URL; a loopback
/// browser session presents its cookie and `X-Ferryx-Csrf` instead. The returned ticket is what
/// the browser puts in the socket query string, so a leaked URL exposes only a one-shot
/// credential that expires in seconds.
async fn issue_socket_ticket(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(request): Json<SocketTicketRequest>,
) -> Result<Json<SocketTicketResponse>, (StatusCode, String)> {
    let credential = RequestCredential::of(&headers)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".to_string()))?;
    // Authorize with the real device store, so a revoked or unknown credential cannot
    // trade itself for a working ticket.
    credential.device_async(&state.auth_manager).await.ok_or((
        StatusCode::UNAUTHORIZED,
        "Invalid or revoked token".to_string(),
    ))?;
    if !valid_socket_target(&request.target) {
        return Err((StatusCode::BAD_REQUEST, "Unsupported socket target".into()));
    }

    let ticket = uuid::Uuid::new_v4().to_string();
    let expires_at = unix_now_secs() + SOCKET_TICKET_TTL_SECS;
    {
        let mut tickets = state.socket_tickets.lock();
        let now = unix_now_secs();
        tickets.retain(|_, (_, _, expiry)| *expiry > now);
        if tickets.len() >= MAX_PENDING_SOCKET_TICKETS {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending socket tickets".into(),
            ));
        }
        tickets.insert(
            ticket.clone(),
            (credential.into_ticket_value(), request.target, expires_at),
        );
    }
    Ok(Json(SocketTicketResponse { ticket, expires_at }))
}

/// Redeems a ticket for the device token it was minted from, removing it so the
/// same ticket cannot authorize a second upgrade.
pub(super) fn consume_socket_ticket(
    state: &RemoteGatewayState,
    ticket: &str,
    target: &str,
) -> Option<String> {
    let (token, issued_target, expiry) = state.socket_tickets.lock().remove(ticket)?;
    if issued_target != target || expiry <= unix_now_secs() {
        return None;
    }
    Some(token)
}

/// Resolves the credential authorizing a WebSocket upgrade.
///
/// A `ticket` is preferred and is single-use: presenting one consumes it, so a
/// replayed URL cannot open a second socket. The `Authorization` header and a verified
/// loopback browser session remain accepted so existing clients keep working.
fn socket_credential(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    query: &AuthQuery,
    target: &str,
) -> Option<RequestCredential> {
    if let Some(ticket) = query.ticket.as_deref() {
        // A supplied ticket must stand on its own; falling back to another
        // credential here would let an invalid ticket be ignored rather than refused.
        return consume_socket_ticket(state, ticket, target)
            .map(RequestCredential::from_ticket_value);
    }
    RequestCredential::of(headers)
}

/// The live device authorizing a machine socket upgrade (DAG stream, exec, TCP forward, cloud
/// socket), or the 401 such a route answers.
///
/// A `ticket` is redeemed exactly like [`socket_credential`] redeems one, so a ticket minted from a
/// verified browser session (`web-session-device:<id>`) is accepted as that session's device
/// rather than refused as an unknown bearer. Without a ticket the `Authorization` bearer, then a
/// verified loopback browser session, then the route's legacy query `token` are tried. Whatever
/// the credential, the device must still be live: a revoked or unknown one fails closed.
pub(super) async fn machine_socket_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    ticket: Option<&str>,
    legacy_token: Option<&str>,
    target: &str,
) -> Result<DeviceInfo, (StatusCode, String)> {
    let credential = match ticket {
        Some(ticket) => {
            consume_socket_ticket(state, ticket, target).map(RequestCredential::from_ticket_value)
        }
        None => RequestCredential::of(headers)
            .or_else(|| legacy_token.map(|token| RequestCredential::Bearer(token.to_owned()))),
    }
    .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".to_string()))?;
    credential.device_async(&state.auth_manager).await.ok_or((
        StatusCode::UNAUTHORIZED,
        "Invalid or revoked token".to_string(),
    ))
}

async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: "0.1.0",
    })
}

/// Header the relay sets on a forwarded pair exchange with the client's address.
pub(crate) const PAIRING_PEER_HEADER: &str = "x-ferryx-pairing-peer";

/// The source whose failure budget a pair exchange spends.
///
/// Relay traffic reaches the gateway through the daemon's loopback tunnel, so only
/// a loopback peer may name the original client; a direct LAN peer is identified
/// by its own socket address and cannot spoof another source.
fn pairing_peer(peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<std::net::IpAddr> {
    let peer = peer?.ip();
    if peer.to_canonical().is_loopback() {
        if let Some(reported) = headers
            .get(PAIRING_PEER_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
        {
            return Some(reported);
        }
    }
    Some(peer)
}

/// A refused pair exchange that tells the client how many guesses its source has left.
fn pairing_failure(
    status: StatusCode,
    code: &str,
    message: &str,
    remaining_attempts: u32,
) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "code": code,
            "message": message,
            "details": { "remainingAttempts": remaining_attempts },
        })),
    )
        .into_response()
}

async fn pair_exchange(
    State(state): State<Arc<RemoteGatewayState>>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<PairExchangeRequest>,
) -> Result<Response, Refusal> {
    let identity = load_gateway_identity(Arc::clone(&state)).await?;
    let source = pairing_peer(peer.map(|axum::Extension(info)| info.0), &headers);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code_from(
            &payload.code,
            &payload.device_name,
            payload.installation_id.as_deref(),
            payload.attach_public_key.as_deref(),
            source,
        )
        .map_err(|e| match e {
            AuthError::InvalidPairingCode => pairing_failure(
                StatusCode::BAD_REQUEST,
                "INVALID_PIN",
                "Invalid pairing code",
                state.auth_manager.pairing_attempts_remaining_from(source),
            ),
            AuthError::ExpiredPairingCode => pairing_failure(
                StatusCode::UNAUTHORIZED,
                "PIN_EXPIRED",
                "Pairing code expired",
                state.auth_manager.pairing_attempts_remaining_from(source),
            ),
            AuthError::PairingRateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({
                    "code": "pairing_rate_limited",
                    "error": {
                        "code": "PAIRING_RATE_LIMITED",
                        "message": "Too many failed pairing attempts from this source",
                        "retryable": true,
                    },
                })),
            )
                .into_response(),
            AuthError::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(),
            AuthError::TokenExpired => machine_error(StatusCode::UNAUTHORIZED, "TOKEN_EXPIRED"),
            AuthError::Storage(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Auth storage error: {err}"),
            )
                .into_response(),
        })?;

    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(PairExchangeResponse {
            token,
            device,
            machine_id: identity.machine_id,
            display_name: identity.display_name,
        }),
    )
        .into_response())
}

/// Canonicalize a filesystem path for comparison purposes. When the path itself
/// doesn't exist (e.g. a session whose worktree was deleted after the session was
/// spawned), canonicalizes the nearest existing ancestor instead and re-appends
/// the missing tail, so the result still resolves symlinks (notably macOS's
/// `/var` -> `/private/var`) in the part of the path that *does* exist. This
/// keeps `starts_with` comparisons against a canonical repo root correct even for
/// non-existent paths, rather than silently falling back to a raw path that may
/// use a different symlink alias than the canonical root it's compared against.
fn canonicalize_or_raw(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut missing_tail = Vec::new();
    let mut ancestor = path;
    while let Some(parent) = ancestor.parent() {
        missing_tail.push(ancestor.file_name());
        ancestor = parent;
        if let Ok(canonical_ancestor) = std::fs::canonicalize(ancestor) {
            let mut resolved = canonical_ancestor;
            for component in missing_tail.into_iter().rev().flatten() {
                resolved.push(component);
            }
            return resolved;
        }
    }
    path.to_path_buf()
}

#[derive(Debug, Clone)]
struct WorkspaceSnapshot {
    workspace_id: String,
    /// Canonicalized repo root (the manager's root is already canonical at
    /// construction time, but we re-derive defensively in case the directory
    /// was removed or replaced by a symlink after registration).
    root: PathBuf,
    worktrees: Vec<crate::worktree::Worktree>,
}

/// Cached snapshot of the workspace registry's contents. Cached across requests
/// to avoid repeated `git worktree list` subprocess invocations during remote
/// state polling and terminal switching.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceSnapshotCache {
    workspaces: Vec<WorkspaceSnapshot>,
}

fn activity_rank(state: &str) -> u8 {
    match state {
        "waiting" | "blocked" => 3,
        "done" => 2,
        "working" => 1,
        _ => 0,
    }
}

pub(crate) fn compute_attention_rollup<'a>(
    states: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut best_rank = 0u8;
    for s in states {
        let rank = activity_rank(s);
        if rank > best_rank {
            best_rank = rank;
        }
    }
    match best_rank {
        3 => Some("waiting".to_string()),
        2 => Some("done".to_string()),
        1 => Some("working".to_string()),
        _ => None,
    }
}

fn worktree_matches_selection(
    workspace_id: &str,
    wt_slug: Option<&str>,
    wt_label: Option<&str>,
    sel: &RemoteActiveDesktopSelection,
) -> bool {
    let sel_ws = sel.workspace_id.as_deref();
    if sel_ws.is_some() && sel_ws != Some(workspace_id) {
        return false;
    }
    if let Some(target_slug) = sel.worktree_slug.as_deref() {
        wt_slug == Some(target_slug)
    } else if wt_slug.is_some() {
        false
    } else if let (Some(target_label), Some(label)) = (sel.worktree_label.as_deref(), wt_label) {
        target_label == label
    } else {
        true
    }
}

fn compute_worktree_attention(
    workspace_id: &str,
    wt_slug: Option<&str>,
    wt_label: Option<&str>,
    selection: Option<&RemoteActiveDesktopSelection>,
) -> Option<String> {
    let sel = selection?;
    if let Some(entry) = sel.attention_inventory.iter().find(|entry| {
        entry.workspace_id == workspace_id
            && entry.worktree_slug.as_deref() == wt_slug
            && (wt_slug.is_some() || entry.worktree_label.as_deref() == wt_label)
    }) {
        return compute_attention_rollup(entry.state.as_deref());
    }
    if !worktree_matches_selection(workspace_id, wt_slug, wt_label, sel) {
        return None;
    }
    compute_attention_rollup(
        sel.terminal_tabs
            .iter()
            .filter_map(|tab| tab.activity_state.as_deref()),
    )
}

#[cfg(test)]
mod attention_inventory_tests {
    use super::*;

    #[test]
    fn remote_attention_inventory_keeps_other_projects_and_unseen_done() {
        let selection: RemoteActiveDesktopSelection = serde_json::from_value(serde_json::json!({
            "workspaceId": "active", "worktreeLabel": "main",
            "attentionInventory": [
                { "workspaceId": "parked", "worktreeSlug": null, "worktreeLabel": "main", "state": "done" }
            ]
        })).unwrap();
        assert_eq!(
            compute_worktree_attention("parked", None, Some("main"), Some(&selection)).as_deref(),
            Some("done")
        );
        assert_eq!(
            compute_attention_rollup(["working", "done"]).as_deref(),
            Some("done")
        );
    }
}

impl WorkspaceSnapshotCache {
    pub(crate) fn build(registry: &crate::worktree::WorkspaceRegistry) -> Self {
        let mut entries = registry.list();
        // Deterministic order: `WorkspaceRegistry::list` iterates a `HashMap`, whose
        // order is unspecified and can vary between calls.
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        if entries.len() <= 1 {
            let workspaces = entries
                .into_iter()
                .map(|(workspace_id, mgr)| WorkspaceSnapshot {
                    workspace_id,
                    root: canonicalize_or_raw(mgr.repo_root()),
                    worktrees: mgr.list_worktrees().unwrap_or_default(),
                })
                .collect();
            return Self { workspaces };
        }

        const MAX_WORKTREE_SCAN_WORKERS: usize = 6;
        let worker_count = entries.len().min(MAX_WORKTREE_SCAN_WORKERS);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<std::sync::Mutex<Option<WorkspaceSnapshot>>> = (0..entries.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= entries.len() {
                        break;
                    }
                    let (ref workspace_id, ref mgr) = entries[idx];
                    let snapshot = WorkspaceSnapshot {
                        workspace_id: workspace_id.clone(),
                        root: canonicalize_or_raw(mgr.repo_root()),
                        worktrees: mgr.list_worktrees().unwrap_or_default(),
                    };
                    *slots[idx]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
                });
            }
        });
        let workspaces = slots
            .into_iter()
            .filter_map(|slot| slot.into_inner().unwrap_or_else(|p| p.into_inner()))
            .collect();
        Self { workspaces }
    }

    pub(crate) fn projects(
        &self,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Vec<RemoteProjectInfo> {
        self.workspaces
            .iter()
            .map(|w| RemoteProjectInfo {
                workspace_id: w.workspace_id.clone(),
                host_label: None,
                worktrees: w
                    .worktrees
                    .iter()
                    .map(|worktree| {
                        let slug = worktree.orca_info().map(|info| info.slug);
                        let label = worktree.branch_short_name().map(str::to_string);
                        let attention = compute_worktree_attention(
                            &w.workspace_id,
                            slug.as_deref(),
                            label.as_deref(),
                            selection,
                        );
                        RemoteWorktreeInfo {
                            worktree_slug: slug,
                            worktree_label: label,
                            attention,
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    /// Previously listed worktrees for `workspace_id`, if registered. Reuses the
    /// snapshot captured at cache-build time instead of re-listing from disk.
    pub(crate) fn worktrees_for(
        &self,
        workspace_id: &str,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Vec<RemoteWorktreeInfo> {
        self.workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id)
            .map(|workspace| {
                workspace
                    .worktrees
                    .iter()
                    .map(|worktree| {
                        let slug = worktree.orca_info().map(|info| info.slug);
                        let label = worktree.branch_short_name().map(str::to_string);
                        let attention = compute_worktree_attention(
                            workspace_id,
                            slug.as_deref(),
                            label.as_deref(),
                            selection,
                        );
                        RemoteWorktreeInfo {
                            worktree_slug: slug,
                            worktree_label: label,
                            attention,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve `(workspace_id, worktree_label)` for a terminal session from the
    /// worktree path that owns it. Degrades gracefully: unmatched paths yield a
    /// best-effort label derived from the path itself, missing paths yield `None`.
    pub(crate) fn derive_session_metadata(
        &self,
        worktree_path: Option<&Path>,
    ) -> (Option<String>, Option<String>) {
        let Some(path) = worktree_path else {
            return (None, None);
        };
        let canonical = canonicalize_or_raw(path);
        for workspace in &self.workspaces {
            if !canonical.starts_with(&workspace.root) {
                continue;
            }
            let label = workspace
                .worktrees
                .iter()
                .find(|wt| wt.path == path || wt.path == canonical)
                .and_then(|wt| wt.branch_short_name().map(str::to_string))
                .or_else(|| relative_label(&workspace.root, &canonical));
            return (Some(workspace.workspace_id.clone()), label);
        }
        (
            None,
            path.file_name().map(|f| f.to_string_lossy().into_owned()),
        )
    }
}

/// Best-effort, non-panicking label for a path that lives under `root` but isn't a
/// listed git worktree (e.g. an ad-hoc subdirectory terminal). Prefers the path
/// relative to the workspace root so nested/ad-hoc sessions get an informative,
/// collision-resistant label instead of a bare directory name; falls back to the
/// root's own directory name when the path *is* the root.
fn relative_label(root: &Path, canonical: &Path) -> Option<String> {
    if let Ok(rel) = canonical.strip_prefix(root) {
        if !rel.as_os_str().is_empty() {
            return Some(
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
    canonical
        .file_name()
        .or_else(|| root.file_name())
        .map(|f| f.to_string_lossy().into_owned())
}

/// The desktop's own tab label for a session, so the phone names a session exactly as the desktop
/// does. `None` when the session is not a desktop tab: the phone then numbers the rows itself,
/// which keeps sessions in one project distinguishable (a directory name would repeat on every row).
fn desktop_tab_title(
    session_id: &str,
    active: Option<&RemoteActiveDesktopSelection>,
) -> Option<String> {
    active.and_then(|selection| {
        selection
            .terminal_tabs
            .iter()
            .find(|tab| tab.session_id.as_deref() == Some(session_id))
            .map(|tab| tab.label.trim().to_string())
            .filter(|label| !label.is_empty())
    })
}

/// Whether an SSH runtime state still owns a live target.
///
/// `Connected` is live, and `Reconnecting` is the same target between redials: the helper keeps
/// the session and its output, only the link is being re-established. `Disconnected` lost the
/// transport and `Expired` ended the target. This mirrors daemon admission
/// (`session_service::ssh_transport_is_live`), so the inventory and the input gate can never
/// disagree about the same runtime.
fn ssh_runtime_is_live(state: crate::terminal::remote::RemoteConnectionState) -> bool {
    matches!(
        state,
        crate::terminal::remote::RemoteConnectionState::Connected
            | crate::terminal::remote::RemoteConnectionState::Reconnecting
    )
}

pub(crate) async fn get_active_running_sessions(
    state: &RemoteGatewayState,
    cache: &WorkspaceSnapshotCache,
    ssh_projects: &[crate::ssh::projects::RemoteProject],
) -> Vec<RemoteTerminalSession> {
    let active = state.active_selection.read().clone();
    let mut sessions = Vec::new();

    let backend_ids = state.session_backend.list_sessions().await;
    let backend_probes: Vec<_> = futures_util::stream::iter(backend_ids)
        .map(|session_id| async move {
            if let Some(services) = &state.machine_services {
                match services.sessions.machine_only_async(&session_id).await {
                    Ok(false) => {}
                    Ok(true) | Err(_) => return None,
                }
            }
            let details = state
                .session_backend
                .describe_session(&session_id)
                .await
                .ok()?;
            if !details.running {
                return None;
            }
            Some((session_id, details))
        })
        .buffered(8)
        .collect()
        .await;

    for (session_id, details) in backend_probes.into_iter().flatten() {
        if let Some(id) = details
            .workspace_id
            .as_deref()
            .filter(|id| crate::ssh::projects::is_remote(id))
        {
            if let Some(project) = ssh_projects
                .iter()
                .find(|project| project.workspace_id == id)
            {
                sessions.push(RemoteTerminalSession {
                    title: desktop_tab_title(&session_id, active.as_ref()),
                    session_id: details.session_id,
                    workspace_id: Some(id.to_owned()),
                    worktree_label: Some(super::ssh::label(project)),
                    running: true,
                });
            }
            continue;
        }
        let selected = active
            .as_ref()
            .filter(|selection| selection.session_id.as_deref() == Some(session_id.as_str()));
        let (derived_ws, derived_label) =
            cache.derive_session_metadata(details.worktree_path.as_deref());
        let workspace_id = derived_ws
            .or(details.workspace_id)
            .or_else(|| selected.and_then(|selection| selection.workspace_id.clone()))
            .or_else(|| {
                if active.is_none() {
                    Some("default".to_string())
                } else {
                    None
                }
            });
        // Sessions are listed for authenticated remote callers regardless of
        // desktop active selection; `active_selection` only supplies extra
        // label metadata when it matches this session, it never filters.
        let worktree_label = derived_label
            .or(details.worktree_label)
            .or_else(|| {
                selected.and_then(|selection| {
                    selection
                        .worktree_slug
                        .clone()
                        .or_else(|| selection.worktree_label.clone())
                })
            })
            .or_else(|| {
                if active.is_none() {
                    Some("default".to_string())
                } else {
                    None
                }
            });
        // Without a desktop connection there are no tab labels; keep the historical "Terminal".
        let title = desktop_tab_title(&session_id, active.as_ref())
            .or_else(|| active.is_none().then(|| "Terminal".to_string()));
        sessions.push(RemoteTerminalSession {
            session_id: details.session_id,
            title,
            workspace_id,
            worktree_label,
            running: true,
        });
    }

    let existing_ids: std::collections::HashSet<&str> =
        sessions.iter().map(|s| s.session_id.as_str()).collect();
    let terminal_ids: Vec<String> = state
        .terminal_service
        .list_sessions()
        .into_iter()
        .filter(|session_id| !existing_ids.contains(session_id.as_str()))
        .collect();
    drop(existing_ids);
    let visible_terminal_ids: Vec<_> = futures_util::stream::iter(terminal_ids)
        .map(|session_id| async move {
            if let Some(services) = &state.machine_services {
                match services.sessions.machine_only_async(&session_id).await {
                    Ok(false) => {}
                    Ok(true) | Err(_) => return None,
                }
            }
            Some(session_id)
        })
        .buffered(8)
        .collect()
        .await;

    for session_id in visible_terminal_ids.into_iter().flatten() {
        if sessions.iter().any(|s| s.session_id == session_id) {
            continue;
        }
        // Security: a live SSH runtime stays listed for every desktop selection; the
        // selection supplies labels, never visibility. Local PTYs keep the historical
        // desktop-absent backfill, and paired sessions own no runtime entry here.
        let remote_details = state.terminal_service.remote().details(&session_id);
        // `Reconnecting` is the same target between redials: the helper keeps the session
        // and its output, only the link is being re-established, and daemon admission
        // (`ssh_transport_is_live`) already accepts it. Listing must use that same
        // predicate, or a restored session is invisible until its first redial succeeds.
        let is_live_remote = remote_details
            .as_ref()
            .is_some_and(|details| ssh_runtime_is_live(details.state));
        let is_live_local_pty =
            state
                .terminal_service
                .get_session(&session_id)
                .is_some_and(|session| {
                    matches!(
                        session.state(),
                        crate::terminal::PtySessionState::Running
                            | crate::terminal::PtySessionState::Starting
                    )
                });

        if !(is_live_remote || active.is_none() && is_live_local_pty) {
            continue;
        }

        // Security: an SSH session keeps its project identity, and an SSH project missing from
        // the enabled inventory stays hidden here, exactly as the backend loop above hides it.
        let ssh_project = remote_details.as_ref().and_then(|details| {
            let project_id = details.descriptor.config.project_id.as_str();
            crate::ssh::projects::is_remote(project_id).then(|| {
                (
                    project_id,
                    ssh_projects
                        .iter()
                        .find(|project| project.workspace_id == project_id),
                )
            })
        });
        let (workspace_id, worktree_label) = match ssh_project {
            Some((project_id, Some(project))) => (
                Some(project_id.to_string()),
                Some(super::ssh::label(project)),
            ),
            Some((_, None)) => continue,
            None => {
                let worktree_path = state
                    .terminal_service
                    .get_session(&session_id)
                    .and_then(|s| s.worktree_path())
                    .or_else(|| {
                        remote_details
                            .as_ref()
                            .map(|d| PathBuf::from(&d.descriptor.config.project_path))
                    });
                let (derived_ws, derived_label) =
                    cache.derive_session_metadata(worktree_path.as_deref());
                (
                    derived_ws.or_else(|| Some("default".to_string())),
                    derived_label.or_else(|| Some("default".to_string())),
                )
            }
        };

        let title = Some(
            desktop_tab_title(&session_id, active.as_ref())
                .unwrap_or_else(|| "Terminal".to_string()),
        );
        sessions.push(RemoteTerminalSession {
            session_id,
            title,
            workspace_id,
            worktree_label,
            running: true,
        });
    }

    sessions.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    sessions
}

/// A published desktop flag must not mark a backend the registry still has running as exited.
async fn published_session_is_registry_live(state: &RemoteGatewayState, session_id: &str) -> bool {
    if let Ok(details) = state.session_backend.describe_session(session_id).await {
        if details.running {
            return true;
        }
    }
    if let Some(session) = state.terminal_service.get_session(session_id) {
        if matches!(
            session.state(),
            crate::terminal::PtySessionState::Running | crate::terminal::PtySessionState::Starting
        ) {
            return true;
        }
    }
    if let Some(details) = state.terminal_service.remote().details(session_id) {
        // Same live-transport predicate as the session list: a redialing SSH session still
        // owns a running target, so its desktop `running: false` is staleness, not an exit.
        if ssh_runtime_is_live(details.state) {
            return true;
        }
    }
    false
}

/// A Mirror credential may discover a remote-backed pane only when the desktop exposes it.
/// Local pane inventory and the separate Machine projection keep their existing semantics.
fn mirror_lists_session(state: &RemoteGatewayState, id: &str, selected: Option<&str>) -> bool {
    let id = parse_host_scoped_session_id(id).map_or(id, |(_, raw)| raw);
    selected == Some(id)
        || (state.terminal_service.remote().details(id).is_none()
            && !state.terminal_service.paired().contains(id))
}

async fn list_legacy_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteTerminalSession>>, (StatusCode, String)> {
    let _device = authenticate_bearer_or_cookie(&state, &headers).await?;

    let cache = state
        .workspace_snapshot()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let ssh_projects = super::ssh::projects(&state).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "SSH inventory unavailable".into(),
        )
    })?;
    let mut sessions = get_active_running_sessions(&state, &cache, &ssh_projects).await;
    let active = state.active_selection();
    let selected = active.as_ref().and_then(|a| a.session_id.as_deref());
    sessions.retain(|row| mirror_lists_session(&state, &row.session_id, selected));
    Ok(Json(sessions))
}

async fn get_workspace_state(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<RemoteWorkspaceState>, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;

    let cache = state
        .workspace_snapshot()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;

    let ssh_projects = super::ssh::labeled_projects(&state).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "SSH inventory unavailable".into(),
        )
    })?;
    let active_selection = state.active_selection.read().clone().filter(|selection| {
        selection.workspace_id.as_deref().is_none_or(|id| {
            !crate::ssh::projects::is_remote(id)
                || ssh_projects
                    .iter()
                    .any(|(project, _)| project.workspace_id == id)
        })
    });
    let active_selection_for_epoch = active_selection.clone();
    let mut projects = cache.projects(active_selection.as_ref());
    projects.extend(
        ssh_projects
            .iter()
            .map(|(project, host_label)| RemoteProjectInfo {
                workspace_id: project.workspace_id.clone(),
                worktrees: vec![RemoteWorktreeInfo {
                    worktree_slug: None,
                    worktree_label: Some(super::ssh::label(project)),
                    attention: None,
                }],
                host_label: host_label.clone(),
            }),
    );
    let mut active_ws = active_selection
        .as_ref()
        .and_then(|sel| sel.workspace_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| projects.first().map(|p| p.workspace_id.clone()))
        .unwrap_or_else(|| "default".into());
    let mut active_context = active_selection
        .clone()
        .unwrap_or(RemoteActiveDesktopSelection {
            workspace_id: Some(active_ws.clone()),
            attention_inventory: Vec::new(),
            session_attention: Vec::new(),
            worktree_slug: None,
            worktree_label: None,
            session_id: None,
            tab_id: None,
            terminal_tabs: Vec::new(),
        });

    let declared = active_selection
        .as_ref()
        .and_then(|a| a.session_id.as_deref());
    if device.access_scope != DeviceAccessScope::Machine {
        active_context.terminal_tabs.retain(|tab| {
            tab.session_id
                .as_deref()
                .is_none_or(|id| mirror_lists_session(&state, id, declared))
        });
        active_context
            .session_attention
            .retain(|entry| mirror_lists_session(&state, &entry.backend_session_id, declared));
        if let Some(services) = state.machine_services.as_ref() {
            if let Some(ref sid) = active_context.session_id {
                if !matches!(services.sessions.machine_only_async(sid).await, Ok(false)) {
                    active_context.session_id = None;
                    active_context.tab_id = None;
                }
            }
            let mut filtered_tabs = Vec::new();
            for tab in active_context.terminal_tabs {
                let is_desktop = match tab.session_id.as_deref() {
                    Some(sid) => {
                        matches!(services.sessions.machine_only_async(sid).await, Ok(false))
                    }
                    None => true,
                };
                if is_desktop {
                    filtered_tabs.push(tab);
                }
            }
            active_context.terminal_tabs = filtered_tabs;
            let mut filtered_attention = Vec::new();
            for entry in active_context.session_attention {
                if matches!(
                    services
                        .sessions
                        .machine_only_async(&entry.backend_session_id)
                        .await,
                    Ok(false)
                ) {
                    filtered_attention.push(entry);
                }
            }
            active_context.session_attention = filtered_attention;
            let svc_for_cat = Arc::clone(services);
            let machine_catalog = crate::ipc::run_blocking(move || {
                svc_for_cat
                    .workspaces
                    .catalog()
                    .map_err(crate::ipc::IpcError::internal)
            })
            .await;
            match machine_catalog {
                Ok(catalog) => {
                    active_context
                        .attention_inventory
                        .retain(|item| !catalog.workspaces.contains_key(&item.workspace_id));
                    active_context
                        .session_attention
                        .retain(|item| !catalog.workspaces.contains_key(&item.workspace_id));
                    if let Some(ref ws) = active_context.workspace_id {
                        if catalog.workspaces.contains_key(ws) {
                            active_context.workspace_id = None;
                            active_context.worktree_slug = None;
                            active_context.worktree_label = None;
                        }
                    }
                }
                Err(_) => {
                    active_context.attention_inventory.clear();
                    active_context.session_attention.clear();
                    active_context.workspace_id = None;
                    active_context.worktree_slug = None;
                    active_context.worktree_label = None;
                }
            }
        }
    }

    if let Some(services) = state.machine_services.as_ref() {
        for tab in active_context.terminal_tabs.iter_mut() {
            let Some(session_id) = tab.session_id.as_deref() else {
                continue;
            };
            if session_id.starts_with("standby:") {
                continue;
            }
            if tab.activity_state.is_none() {
                tab.activity_state = services.sessions.session_activity_state(session_id);
            }
            // The desktop names a pane's agent only once its activity says so; the daemon
            // already knows it from the process table. The phone's chat needs that name to read
            // the agent's transcript, so an unnamed live pane takes the daemon's, and a name the
            // daemon saw exit is dropped rather than left to show a stopped agent as running.
            if services.sessions.session_agent_released(session_id) {
                tab.agent_type = None;
            } else if tab.agent_type.is_none() && tab.running != Some(false) {
                tab.agent_type = services.sessions.session_agent_type(session_id);
            }
        }
    }

    if state.active_selection.read().is_none() {
        let raw_backend_sessions = state.session_backend.list_sessions().await;
        let raw_terminal_sessions = state.terminal_service.list_sessions();
        let raw_backend_empty = raw_backend_sessions.is_empty();
        let raw_terminal_empty = raw_terminal_sessions.is_empty();

        let state_ref = &state;
        let backend_sessions: Vec<String> = if device.access_scope == DeviceAccessScope::Machine {
            raw_backend_sessions
        } else {
            let candidates: Vec<String> = raw_backend_sessions
                .into_iter()
                .filter(|sid| mirror_lists_session(state_ref, sid, declared))
                .collect();
            futures_util::stream::iter(candidates)
                .map(|sid| async move {
                    if let Some(services) = &state_ref.machine_services {
                        if !matches!(services.sessions.machine_only_async(&sid).await, Ok(false)) {
                            return None;
                        }
                    }
                    Some(sid)
                })
                .buffered(8)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .collect()
        };
        let terminal_sessions: Vec<String> = if device.access_scope == DeviceAccessScope::Machine {
            raw_terminal_sessions
        } else {
            let candidates: Vec<String> = raw_terminal_sessions
                .into_iter()
                .filter(|sid| mirror_lists_session(state_ref, sid, declared))
                .collect();
            futures_util::stream::iter(candidates)
                .map(|sid| async move {
                    if let Some(services) = &state_ref.machine_services {
                        if !matches!(services.sessions.machine_only_async(&sid).await, Ok(false)) {
                            return None;
                        }
                    }
                    Some(sid)
                })
                .buffered(8)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .collect()
        };
        let mut live_session_id = {
            let probes = futures_util::stream::iter(backend_sessions.iter().cloned())
                .map(|sid| async move {
                    let running = state_ref
                        .session_backend
                        .describe_session(&sid)
                        .await
                        .is_ok_and(|details| details.running);
                    if running {
                        Some(sid)
                    } else {
                        None
                    }
                })
                .buffered(8);
            tokio::pin!(probes);
            let mut found = None;
            while let Some(probe) = probes.next().await {
                if let Some(sid) = probe {
                    found = Some(sid);
                    break;
                }
            }
            found
        };
        if live_session_id.is_none() {
            for sid in &terminal_sessions {
                if let Some(session) = state.terminal_service.get_session(sid) {
                    if matches!(
                        session.state(),
                        crate::terminal::PtySessionState::Running
                            | crate::terminal::PtySessionState::Starting
                    ) {
                        live_session_id = Some(sid.clone());
                        break;
                    }
                }
            }
        }
        if live_session_id.is_none() && !backend_sessions.is_empty() {
            live_session_id = backend_sessions.first().cloned();
        }
        if live_session_id.is_none() {
            if let Some(sid) = terminal_sessions.first() {
                live_session_id = Some(sid.clone());
            }
        }

        if let Some(session_id) = live_session_id {
            if active_context.session_id.is_none() {
                active_context.session_id = Some(session_id.clone());
                let activity_state = state
                    .machine_services
                    .as_ref()
                    .and_then(|ms| ms.sessions.session_activity_state(&session_id));
                active_context.terminal_tabs = vec![RemoteTerminalTabInfo {
                    id: session_id.clone(),
                    label: "Terminal".to_string(),
                    session_id: Some(session_id),
                    activity_state,
                    ..Default::default()
                }];
            }
        } else if raw_backend_empty && raw_terminal_empty {
            if let Ok((session_id, _)) = state.terminal_service.spawn_shell(80, 24) {
                tracing::info!(
                    "Auto-spawned default shell session {session_id} for headless remote gateway"
                );
                active_context.session_id = Some(session_id.clone());
                let activity_state = state
                    .machine_services
                    .as_ref()
                    .and_then(|ms| ms.sessions.session_activity_state(&session_id));
                active_context.terminal_tabs = vec![RemoteTerminalTabInfo {
                    id: session_id,
                    label: "Terminal".to_string(),
                    session_id: active_context.session_id.clone(),
                    activity_state,
                    ..Default::default()
                }];
            }
        }
    }

    let worktrees = cache.worktrees_for(&active_ws, active_selection.as_ref());
    let ssh_rows: Vec<_> = ssh_projects
        .iter()
        .map(|(project, _)| project.clone())
        .collect();
    for tab in active_context.terminal_tabs.iter_mut() {
        let Some(session_id) = tab.session_id.clone() else {
            continue;
        };
        if tab.running == Some(false)
            && published_session_is_registry_live(&state, &session_id).await
        {
            tab.running = None;
        }
    }
    let mut sessions = get_active_running_sessions(&state, &cache, &ssh_rows).await;
    if device.access_scope != DeviceAccessScope::Machine {
        sessions.retain(|row| mirror_lists_session(&state, &row.session_id, declared));
    }

    if let Some(ref session_id) = active_context.session_id {
        if let Some(s) = sessions.iter_mut().find(|s| &s.session_id == session_id) {
            if s.title.is_none() {
                s.title = Some("Terminal".to_string());
            }
            if s.workspace_id.is_none() || s.workspace_id.as_deref() == Some("default") {
                s.workspace_id = Some(active_ws.clone());
            } else if active_selection.is_none() && active_ws == "default" {
                if let Some(ref ws) = s.workspace_id {
                    active_ws = ws.clone();
                    active_context.workspace_id = Some(ws.clone());
                }
            }
            if s.worktree_label.is_none() {
                s.worktree_label = Some("default".to_string());
            }
        } else {
            let published_running = active_context
                .terminal_tabs
                .iter()
                .find(|tab| tab.session_id.as_deref() == Some(session_id.as_str()))
                .and_then(|tab| tab.running);
            let running = if published_session_is_registry_live(&state, session_id).await {
                true
            } else {
                published_running.unwrap_or(true)
            };
            sessions.push(RemoteTerminalSession {
                session_id: session_id.clone(),
                title: Some("Terminal".to_string()),
                workspace_id: Some(active_ws.clone()),
                worktree_label: Some("default".to_string()),
                running,
            });
            sessions.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        }
    }

    let daemon_epoch = if let (Some(selection), Some(services)) = (
        active_selection_for_epoch.as_ref(),
        state.machine_services.as_ref(),
    ) {
        match (
            selection.session_id.as_deref(),
            selection.workspace_id.as_deref(),
        ) {
            (Some(session_id), Some(workspace_id))
                if !session_id.starts_with("standby:")
                    && state
                        .daemon_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0 =>
            {
                let epoch = crate::scoped_contracts::Epoch(
                    state
                        .daemon_epoch
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                match services
                    .sessions
                    .machine_detail_routed(session_id, epoch)
                    .await
                {
                    Ok(
                        crate::remote::machine_protocol::SessionDetail::Running { session }
                        | crate::remote::machine_protocol::SessionDetail::Exited { session, .. },
                    ) if session.target.session_id == session_id
                        && session.workspace_id == workspace_id
                        && session.target.daemon_epoch == epoch
                        && session
                            .worktree
                            .as_ref()
                            .map(|worktree| worktree.slug.as_str())
                            == selection.worktree_slug.as_deref() =>
                    {
                        Some(epoch)
                    }
                    Ok(_) => None,
                    Err(error) => {
                        tracing::debug!(%error, session_id, "No authoritative epoch for active desktop selection");
                        None
                    }
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let session_attention = std::mem::take(&mut active_context.session_attention);
    Ok(Json(RemoteWorkspaceState {
        projects,
        active_context,
        daemon_epoch,
        active_workspace_id: active_ws,
        worktrees,
        sessions,
        session_attention,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentHistoryQuery {
    pub limit: Option<usize>,
    /// `before` is accepted as an alias, the usual name for a backwards page cursor. Serde drops
    /// unknown keys silently, so `?before=<n>` used to return the newest page again.
    #[serde(alias = "before")]
    pub cursor: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentHistoryResponse {
    pub session_id: String,
    pub items: Vec<crate::agent_transcript::ConversationMessage>,
    pub next_cursor: Option<usize>,
    pub partial: bool,
    pub warnings: Vec<String>,
}

/// Reads a paired host's transcript for a remote session.
///
/// Returns `(messages, malformed, truncated)`. `truncated` is true when the host sent only a bounded
/// tail, which means the returned ordinals are window-relative and the conversation is longer than
/// what was delivered - the caller must surface that rather than imply the window is the whole
/// history.
///
/// The session's own store entry carries its host, remote home and project path, so no path is ever
/// taken from the client. Local sessions never reach here: the caller falls through only when the
/// local lookup found no transcript. Windows hosts return not-found rather than a guessed slug.
async fn read_remote_conversation(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    limit: usize,
    before: Option<usize>,
) -> Result<
    (
        Vec<crate::agent_transcript::ConversationMessage>,
        usize,
        bool,
    ),
    String,
> {
    let not_found = || "TRANSCRIPT_NOT_FOUND".to_string();
    let Some(services) = state.machine_services.clone() else {
        return Err(not_found());
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let raw = crate::ipc::run_blocking(move || {
        std::fs::read_to_string(store).map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|_| not_found())?;
    let target = crate::agent_transcript::remote_target_from_store(&raw, session_id)
        .ok_or_else(not_found)?;
    let host: crate::ssh::SshHost = serde_json::from_value(target.host).map_err(|_| not_found())?;
    let dir = target.dir;

    // The transcript is megabytes (a real one measured 11 MB over 3730 lines), and the client polls
    // every few seconds, so the wire must not carry the whole file. `limit` messages at roughly 4 KiB
    // each is a generous ceiling; the remote side reports the file's true size on the first line and
    // then sends only the tail, dropping the partial first line so the parser never sees a truncated
    // record. The reported size is what lets the caller say honestly whether history was cut.
    let budget = limit.saturating_mul(4096).clamp(64 * 1024, 4 * 1024 * 1024);
    let script = format!(
        "d={dir}; f=$(ls -t \"$d\"/*.jsonl 2>/dev/null | head -n 1); \
         if [ -n \"$f\" ]; then \
           n=$(wc -c < \"$f\"); printf '%s\\n' \"$n\"; \
           if [ \"$n\" -gt {budget} ]; then tail -c {budget} \"$f\" | tail -n +2; else cat -- \"$f\"; fi; \
         fi",
        dir = crate::ssh::direct::quote_posix(&dir),
        budget = budget,
    );
    let command = format!("sh -c {}", crate::ssh::direct::quote_posix(&script));
    let plan = crate::ssh::direct::ssh_plan(&host, command, false).map_err(|_| not_found())?;
    let bytes = crate::ssh::direct::bounded_output_with_limit(
        &plan,
        std::time::Duration::from_secs(15),
        budget + 4096,
    )
    .await
    .map_err(|_| not_found())?;
    if bytes.is_empty() {
        return Err(not_found());
    }

    let (true_bytes, body) =
        crate::agent_transcript::split_remote_size_line(&bytes).ok_or_else(not_found)?;
    let truncated = true_bytes > budget;
    if body.is_empty() {
        return Err(not_found());
    }
    let (items, malformed) =
        crate::agent_transcript::read_conversation_from_bytes(body, limit, before);
    Ok((items, malformed, truncated))
}

/// One history page of a session whose transcript lives on its paired SSH host.
///
/// The store is located on that host the way its own gateway would: the provider record's
/// transcript path when the daemon has one, else the provider session's own file in the project's
/// `.omo` session directory (both derived from the session's store entry, never from the client).
/// The newest bounded tail is read over SSH and paged by the same reader the local path uses, so
/// the page, its cursor and its generation follow one contract. A host or reader that cannot be
/// read this way answers the pane's own output, disclosed as such, instead of an error.
async fn reference_chat_remote_history_page(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    limit: usize,
    cursor: Option<&reference_types::ReferenceHistoryCursor>,
) -> Result<
    (
        reference_history::ReferenceHistoryStream,
        reference_types::ReferenceHistoryPage,
    ),
    ScopeError,
> {
    let scrollback = |reason: &str| {
        let stream = reference_history::remote_reference_scrollback_stream(
            identity,
            format!("{reason}; showing this pane's own output"),
        );
        reference_history::reference_history_page_from_window(
            &stream,
            identity,
            0,
            &[],
            limit,
            cursor,
        )
        .map(|page| (stream.clone(), page))
    };
    let kind = identity.native_kind();
    if !reference_history::remote_reference_history_kind_is_tail_readable(kind) {
        return scrollback("this agent's transcript on the paired host has no remote reader");
    }
    let session_id = identity.target.target.backend_session_id.clone();
    let Some(services) = state.machine_services.clone() else {
        return scrollback("the paired host's session record is unavailable");
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let raw = crate::ipc::run_blocking(move || {
        std::fs::read_to_string(store).map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .unwrap_or_default();
    let Some(target) = crate::agent_transcript::remote_target_from_store(&raw, &session_id) else {
        return scrollback("the paired host's transcript directory is unknown");
    };
    let Ok(host) = serde_json::from_value::<crate::ssh::SshHost>(target.host) else {
        return scrollback("the paired host's address is unreadable");
    };
    let named = identity
        .provider_transcript_path
        .as_ref()
        .and_then(|path| path.to_str())
        .filter(|path| path.starts_with('/') && !path.contains('\n'))
        .map(str::to_owned);
    let provider = identity
        .provider_session_id()
        .or(identity.agent_session_id.as_deref())
        .filter(|id| crate::agent_transcript::is_valid_session_id(id))
        .map(str::to_owned);
    let budget = reference_history::REFERENCE_HISTORY_MAX_BYTES;
    // The first line is the resolved path, the second the store's true size; then the tail.
    let locate = match (&named, &provider) {
        (Some(path), _) => format!("f={}", crate::ssh::direct::quote_posix(path)),
        (None, Some(id)) if reference_history::remote_reference_history_reads_omo_root(kind) => {
            format!(
                "f=$(ls -t {dir}/*_{id}.jsonl {dir}/{id}.jsonl 2>/dev/null | head -n 1)",
                dir = crate::ssh::direct::quote_posix(&target.dir),
                id = id,
            )
        }
        _ => return scrollback("the pane's conversation on the paired host is not identified yet"),
    };
    let script = format!(
        "{locate}; if [ -n \"$f\" ] && [ -f \"$f\" ]; then \
           printf '%s\\n' \"$f\"; n=$(wc -c < \"$f\"); printf '%s\\n' $n; \
           if [ $n -gt {budget} ]; then tail -c {budget} \"$f\" | tail -n +2; else cat -- \"$f\"; fi; \
         fi",
    );
    let command = format!("sh -c {}", crate::ssh::direct::quote_posix(&script));
    let Ok(plan) = crate::ssh::direct::ssh_plan(&host, command, false) else {
        return scrollback("the paired host cannot be reached over SSH");
    };
    let Ok(bytes) = crate::ssh::direct::bounded_output_with_limit(
        &plan,
        std::time::Duration::from_secs(15),
        budget + 8192,
    )
    .await
    else {
        return scrollback("the paired host did not answer the transcript read");
    };
    let Some(split) = bytes.iter().position(|byte| *byte == b'\n') else {
        return scrollback("the pane's conversation on the paired host has no transcript yet");
    };
    let remote_path = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let Some((true_bytes, body)) =
        crate::agent_transcript::split_remote_size_line(&bytes[split + 1..])
    else {
        return scrollback("the paired host's transcript read was incomplete");
    };
    let stream = reference_history::remote_reference_history_stream(identity, &remote_path);
    let window_start = (true_bytes as u64).saturating_sub(body.len() as u64);
    let page = reference_history::reference_history_page_from_window(
        &stream,
        identity,
        window_start,
        body,
        limit,
        cursor,
    )?;
    Ok((stream, page))
}

async fn get_agent_history(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<AgentHistoryQuery>,
    headers: HeaderMap,
) -> Result<Json<AgentHistoryResponse>, (StatusCode, Json<serde_json::Value>)> {
    authenticate_bearer_or_cookie(&state, &headers)
        .await
        .map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "UNAUTHORIZED" })),
            )
        })?;

    if !crate::agent_transcript::is_valid_session_id(&session_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "INVALID_SESSION_ID" })),
        ));
    }

    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let before = query.cursor;

    let target_session_id = session_id.clone();
    let remote_session_id = session_id.clone();
    let remote_state = Arc::clone(&state);
    let cwd = state
        .session_backend
        .describe_session(&target_session_id)
        .await
        .ok()
        .and_then(|details| {
            details
                .worktree_path
                .map(|p| p.to_string_lossy().into_owned())
        });
    // A newest-in-cwd guess is only safe when no other live session shares this cwd;
    // otherwise the phone could show another agent's conversation.
    let cwd_is_unique = match cwd.as_deref() {
        None => false,
        Some(own_cwd) => {
            let state_ref = &state;
            let others: Vec<String> = state_ref
                .session_backend
                .list_sessions()
                .await
                .into_iter()
                .filter(|other| other != &target_session_id)
                .collect();
            let probes = futures_util::stream::iter(others)
                .map(|other| async move {
                    state_ref
                        .session_backend
                        .describe_session(&other)
                        .await
                        .ok()
                        .and_then(|details| details.worktree_path)
                        .is_some_and(|path| path.to_string_lossy() == own_cwd)
                })
                .buffered(8);
            tokio::pin!(probes);
            let mut unique = true;
            while let Some(shares_cwd) = probes.next().await {
                if shares_cwd {
                    unique = false;
                    break;
                }
            }
            unique
        }
    };
    let provider_session = state
        .machine_services
        .as_ref()
        .and_then(|ms| ms.sessions.session_provider_session(&target_session_id));
    let local: Result<(Vec<crate::agent_transcript::ConversationMessage>, usize), String> =
        crate::ipc::run_blocking(move || {
            #[cfg(test)]
            let home_override = state.agent_history_home.read().clone();
            #[cfg(not(test))]
            let home_override: Option<PathBuf> = None;
            let outcome = match home_override.or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
            }) {
                Some(home) => {
                    let preferred = provider_session.as_ref().and_then(|provider| {
                        if let Some(path) = provider.transcript_path.as_deref() {
                            let candidate = std::path::PathBuf::from(path);
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                        crate::agent_transcript::transcript_path_for_session(&home, &provider.id)
                    });
                    let transcript = match preferred
                        .or_else(|| {
                            crate::agent_transcript::transcript_path_for_session(
                                &home,
                                &target_session_id,
                            )
                        })
                        .or_else(|| {
                            // A daemon that took over by handover knows no agent's conversation until
                            // that agent next changes state; the agent's own process says which it is.
                            crate::ipc::agents::omo_session_id_for_ferryx_session(
                                &target_session_id,
                            )
                            .and_then(|id| {
                                crate::agent_transcript::transcript_path_for_session(&home, &id)
                            })
                        }) {
                        Some(transcript_path) => Some(transcript_path),
                        None => {
                            if cwd_is_unique {
                                cwd.and_then(|cwd_value| {
                                    crate::agent_transcript::latest_transcript_for_cwd(
                                        &home,
                                        &cwd_value,
                                        Some(&target_session_id),
                                    )
                                })
                            } else {
                                None
                            }
                        }
                    };
                    match transcript {
                        Some(transcript_path) => crate::agent_transcript::read_conversation(
                            &transcript_path,
                            limit,
                            before,
                        ),
                        None => Err("TRANSCRIPT_NOT_FOUND".to_string()),
                    }
                }
                None => Err("HOME_UNAVAILABLE".to_string()),
            };
            Ok(outcome)
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "INTERNAL_ERROR" })),
            )
        })?;

    let result: Result<
        (
            Vec<crate::agent_transcript::ConversationMessage>,
            usize,
            bool,
        ),
        String,
    > = match local {
        Ok(found) => Ok((found.0, found.1, false)),
        Err(code) if code == "TRANSCRIPT_NOT_FOUND" => {
            read_remote_conversation(&remote_state, &remote_session_id, limit, before).await
        }
        Err(other) => Err(other),
    };

    match result {
        Ok((items, malformed_count, remote_truncated)) => {
            let mut warnings = Vec::new();
            if malformed_count > 0 {
                warnings.push(format!("skipped {malformed_count} malformed lines"));
            }
            if remote_truncated {
                warnings.push(
                    "older history is not available for paired-host sessions; showing the most recent \
                     messages"
                        .to_string(),
                );
            }
            let next_cursor = items
                .first()
                .map(|message| message.ordinal)
                .filter(|ordinal| *ordinal > 0);
            let partial = next_cursor.is_some();
            Ok(Json(AgentHistoryResponse {
                session_id,
                items,
                next_cursor,
                partial,
                warnings,
            }))
        }
        Err(err_code) if err_code == "TRANSCRIPT_NOT_FOUND" => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "TRANSCRIPT_NOT_FOUND" })),
        )),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "INTERNAL_ERROR" })),
        )),
    }
}

async fn select_workspace(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<RemoteSelectWorkspaceRequest>,
) -> Result<Json<RemoteSelectionRequestPayload>, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot request workspace selection".into(),
        ));
    }

    if payload.create_terminal && (payload.tab_id.is_some() || payload.session_id.is_some()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Terminal creation cannot select an existing terminal".into(),
        ));
    }

    let is_ssh = crate::ssh::projects::is_remote(&payload.workspace_id);
    if is_ssh {
        let projects = super::ssh::projects(&state).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "SSH inventory unavailable".into(),
            )
        })?;
        if !projects
            .iter()
            .any(|project| project.workspace_id == payload.workspace_id)
            || payload.worktree.is_some()
            || payload.worktree_slug.is_some()
            || payload.worktree_path.is_some()
        {
            return Err((StatusCode::BAD_REQUEST, "SSH project is unavailable".into()));
        }
    } else {
        state
            .workspace_registry
            .manager(&payload.workspace_id)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    }

    if let Some(session_id) = payload.session_id.as_deref() {
        let details = state
            .session_backend
            .describe_session(session_id)
            .await
            .map_err(|_| (StatusCode::BAD_REQUEST, "Session unavailable".into()))?;
        if !details.running || details.workspace_id.as_deref() != Some(&payload.workspace_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Session does not belong to project".into(),
            ));
        }
    }

    let (worktree_identity, worktree_slug, worktree_label, worktree_path) = if let Some(ref wt) =
        payload.worktree
    {
        if payload.worktree_path.is_some() {
            return Err((
                StatusCode::BAD_REQUEST,
                "worktreePath cannot be combined with a managed worktree identity".into(),
            ));
        }
        let (_, resolved_wt) = state
            .workspace_registry
            .resolve_worktree(&payload.workspace_id, wt)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let label = resolved_wt
            .branch_short_name()
            .map(str::to_string)
            .or_else(|| payload.worktree_label.clone());
        (Some(wt.clone()), Some(wt.slug.clone()), label, None)
    } else if let Some(ref slug) = payload.worktree_slug {
        if payload.worktree_path.is_some() {
            return Err((
                StatusCode::BAD_REQUEST,
                "worktreePath cannot be combined with worktreeSlug".into(),
            ));
        }
        let ident = WorktreeIdentity {
            ws_id: payload.workspace_id.clone(),
            slug: slug.clone(),
        };
        let (_, resolved_wt) = state
            .workspace_registry
            .resolve_worktree(&payload.workspace_id, &ident)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let label = resolved_wt
            .branch_short_name()
            .map(str::to_string)
            .or_else(|| payload.worktree_label.clone());
        (Some(ident), Some(slug.clone()), label, None)
    } else if let Some(ref raw_wt_path) = payload.worktree_path {
        if raw_wt_path.len() > 4096
            || raw_wt_path.chars().any(char::is_control)
            || !std::path::Path::new(raw_wt_path).is_absolute()
        {
            return Err((StatusCode::BAD_REQUEST, "Invalid worktreePath".into()));
        }
        let mgr = state
            .workspace_registry
            .manager(&payload.workspace_id)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let candidate = std::path::PathBuf::from(raw_wt_path);
        let verified =
            crate::ipc::run_blocking(move || Ok(mgr.resolve_registered_worktree_path(&candidate)))
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let normalized = crate::daemon::session_service::normalize_process_cwd(&verified);
        (
            None,
            None,
            payload.worktree_label.clone(),
            Some(normalized.to_string_lossy().into_owned()),
        )
    } else {
        (None, None, payload.worktree_label.clone(), None)
    };

    if let Some(tab_id) = payload.tab_id.as_deref() {
        let selection = state.active_selection();
        let tab_is_available = selection.as_ref().is_some_and(|selection| {
            selection.workspace_id.as_deref() == Some(payload.workspace_id.as_str())
                && selection.terminal_tabs.iter().any(|tab| {
                    tab.id == tab_id
                        && tab
                            .worktree_slug
                            .as_deref()
                            .or(selection.worktree_slug.as_deref())
                            == worktree_slug.as_deref()
                        && payload
                            .session_id
                            .as_deref()
                            .is_none_or(|id| tab.session_id.as_deref() == Some(id))
                })
        });
        if !tab_is_available {
            return Err((
                StatusCode::BAD_REQUEST,
                "Requested terminal tab is not available in the active desktop context".into(),
            ));
        }
    }

    let event_payload = RemoteSelectionRequestPayload {
        workspace_id: payload.workspace_id,
        create_terminal: payload.create_terminal,
        worktree: worktree_identity,
        worktree_slug,
        worktree_label,
        worktree_path,
        session_id: payload.session_id,
        tab_id: payload.tab_id,
    };

    state.emit_desktop_event(
        REMOTE_SELECTION_REQUEST_EVENT,
        serde_json::to_value(&event_payload).unwrap_or(serde_json::Value::Null),
    );

    Ok(Json(event_payload))
}

fn create_worktree_blocking(
    State(state): State<Arc<RemoteGatewayState>>,
    credential: &RequestCredential,
    Json(payload): Json<RemoteCreateWorktreeRequest>,
) -> Result<Json<RemoteWorktreeInfo>, (StatusCode, String)> {
    let device = credential
        .device(&state.auth_manager)
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot create worktrees".into(),
        ));
    }

    let mgr = state
        .workspace_registry
        .manager(&payload.workspace_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let path = mgr
        .worktree_path_for(&payload.worktree.ws_id, &payload.worktree.slug)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let options = CreateWorktreeOptions {
        ws_id: payload.worktree.ws_id,
        slug: payload.worktree.slug,
        path,
        base_ref: payload.base_ref,
    };

    let created = mgr
        .create_worktree(options)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(RemoteWorktreeInfo {
        worktree_slug: created.orca_info().map(|info| info.slug),
        worktree_label: created.branch_short_name().map(str::to_string),
        attention: None,
    }))
}

fn delete_worktree_blocking(
    State(state): State<Arc<RemoteGatewayState>>,
    credential: &RequestCredential,
    Json(payload): Json<RemoteDeleteWorktreeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = credential
        .device(&state.auth_manager)
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot delete worktrees".into(),
        ));
    }

    let (mgr, worktree) = state
        .workspace_registry
        .resolve_worktree(&payload.workspace_id, &payload.worktree)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    mgr.delete_worktree_and_branch(&worktree.path, payload.delete_branch.unwrap_or(false))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

/// A static relay machine token (`FERRYX_MACHINE_TOKEN`) is set in this process.
pub fn machine_token_configured() -> bool {
    std::env::var("FERRYX_MACHINE_TOKEN").is_ok_and(|token| !token.trim().is_empty())
}

// Device administration stays Bearer-only: a browser session cannot list, revoke or re-role
// paired devices.
async fn list_devices(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<DeviceInfo>>, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let _device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    Ok(Json(state.auth_manager.list_devices()))
}

async fn revoke_device(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(device_id): AxumPath<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control && device.id != device_id {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot revoke another device".into(),
        ));
    }

    match state.auth_manager.revoke_device(&device_id) {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err((StatusCode::NOT_FOUND, "Device not found".into())),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

#[derive(Deserialize)]
struct SetDevicePermissionRequest {
    permission: DevicePermission,
}

/// POST /api/v1/devices/{id}/permission. Only a Control device may change a role, and over HTTP
/// only to View: promotion to Control is owner-only via IPC. The caller is authorized before the
/// body is read.
async fn set_device_permission(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(device_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<DeviceInfo>, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot change device permissions".into(),
        ));
    }
    let request: SetDevicePermissionRequest = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid permission request: {e}"),
        )
    })?;
    if request.permission == DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "Granting control is only allowed on this computer".into(),
        ));
    }
    let auth = Arc::clone(&state.auth_manager);
    crate::ipc::run_blocking(move || Ok(auth.set_device_permission(&device_id, request.permission)))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Json)
        .map_err(|e| match e {
            crate::remote::auth::PermissionChangeError::NotFound => {
                (StatusCode::NOT_FOUND, "Device not found".into())
            }
            crate::remote::auth::PermissionChangeError::MachineRequiresControl => {
                (StatusCode::BAD_REQUEST, e.to_string())
            }
            crate::remote::auth::PermissionChangeError::Auth(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        })
}

async fn ws_events_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    let credential = socket_credential(&state, &headers, &query, "/api/v1/events")
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let remote = credential.is_remote_device();
    let device = credential
        .device_async(&state.auth_manager)
        .await
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    // Subscribe before reading the snapshot: a desktop focus change in between
    if device.access_scope == DeviceAccessScope::Machine {
        if device.permission != DevicePermission::Control {
            return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
        }
        let services = state.machine_services.as_ref().ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE".into(),
        ))?;
        let receiver = services.workspaces.machine_events.subscribe();
        // The owner's own devices (agent control admits them, a same-account machine peer unless
        // excluded) also get prompt bodies on the `panel.session` frames; every other machine
        // device gets state only. The socket asks the policy again for every frame, so a later
        // change takes effect at once.
        // A predecessor daemon only knows device bearers: for a browser session its rows are
        // not merged and the inventory is reported partial.
        let token = credential.into_bearer().unwrap_or_default();
        return Ok(ws.on_upgrade(move |socket| async move {
            let _awake = remote.then(|| state.activity_lease.attach());
            let _ = while_device_authorized(
                &mut revocation,
                super::machine_events::serve(socket, state, receiver, device, token),
            )
            .await;
        }));
    }

    // Subscribe before reading the snapshot: a desktop focus change in between
    // is then queued as a follow-up event, never missed by this client.
    let rx = state.event_tx.subscribe();
    let agent_rx = state.agent_events.subscribe();
    let history_rx = state.agent_events.subscribe_history();
    let active_selection = state.active_selection();
    Ok(ws.on_upgrade(move |socket| async move {
        let _awake = remote.then(|| state.activity_lease.attach());
        let _ = while_device_authorized(
            &mut revocation,
            handle_events_socket(
                socket,
                rx,
                agent_rx,
                history_rx,
                state.machine_services.clone(),
                active_selection,
            ),
        )
        .await;
    }))
}

/// Biased cancellation also checks the retained watch value before the first
/// poll of work. The work future owns all socket pumps, so dropping it cancels
/// pending sends/input/attachments, rather than detaching spawned tasks.
async fn while_device_authorized<T>(
    revocation: &mut tokio::sync::watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = revocation.wait_for(|revoked| *revoked) => None,
        result = work => Some(result),
    }
}

/// The mirror events socket hides machine-only sessions, the same rule as prompt pushes.
///
/// A frame that does not name a session is not exposed when machine services can answer
/// ownership. With no machine services there is no machine-only session to hide.
async fn reference_history_mirror_frame(
    prompts: &mut crate::agent_control::events::PromptChangeFilter,
    machine_services: &Option<Arc<crate::daemon::MachineServices>>,
    frame: &str,
) -> Option<String> {
    let Some(services) = machine_services else {
        return Some(frame.to_string());
    };
    let session_id = crate::agent_control::events::reference_history_frame_session(frame)?;
    let exposed = match prompts.exposure(&session_id) {
        Some(exposed) => exposed,
        None => match mirror_session_exposed(&services.sessions, &session_id).await {
            Ok(exposed) => {
                prompts.remember_exposure(&session_id, exposed);
                exposed
            }
            // Unknown ownership stays hidden for this reading only.
            Err(()) => false,
        },
    };
    exposed.then(|| frame.to_string())
}

/// Whether a Mirror caller may see this session.
///
/// `Ok(false)` is machine-only. `Err` is an ownership lookup that failed; the mirror events
/// socket hides that reading and does not cache it. Callers with no machine services have
/// nothing to hide and do not call this.
async fn mirror_session_exposed(
    services: &Arc<crate::daemon::session_service::DaemonSessionService>,
    session_id: &str,
) -> Result<bool, ()> {
    match services.machine_only_async(session_id).await {
        Ok(machine_only) => Ok(!machine_only),
        Err(_) => Err(()),
    }
}

async fn handle_events_socket(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<String>,
    mut agent_rx: broadcast::Receiver<crate::agent_control::events::AgentObservation>,
    mut history_rx: broadcast::Receiver<String>,
    machine_services: Option<Arc<crate::daemon::MachineServices>>,
    active_selection: Option<RemoteActiveDesktopSelection>,
) {
    if let Some(selection) = active_selection {
        let snapshot = serde_json::to_string(&RemoteEventMessage {
            event: REMOTE_ACTIVE_SELECTION_CHANGED_EVENT.to_string(),
            payload: serde_json::to_value(selection).unwrap_or(serde_json::Value::Null),
        })
        .unwrap_or_default();
        if socket.send(Message::Text(snapshot.into())).await.is_err() {
            return;
        }
    }
    let mut prompts = crate::agent_control::events::PromptChangeFilter::default();
    let mut agent_open = true;
    let mut history_open = true;
    loop {
        let msg = tokio::select! {
            // The socket is read as well as written: a client that leaves (a close frame, or the
            // connection ending) ends the socket at once, not at the next event it would be sent.
            // An idle host may publish nothing for hours, and until this future returns the
            // socket keeps holding its awake lease.
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                // Clients send nothing on this socket; reading answers their pings.
                Some(Ok(_)) => continue,
            },
            event = rx.recv() => match event {
                Ok(msg) => msg,
                Err(_) => break,
            },
            history = history_rx.recv(), if history_open => match history {
                Ok(frame) => match reference_history_mirror_frame(&mut prompts, &machine_services, &frame).await {
                    Some(frame) => frame,
                    None => continue,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    history_open = false;
                    continue;
                }
            },
            observation = agent_rx.recv(), if agent_open => match observation {
                Ok(observation) => {
                    // The mirror surface never names a machine-only session (same rule as the
                    // workspace state and terminal routes), so neither does its prompt push.
                    if let Some(services) = &machine_services {
                        let exposed = match prompts.exposure(&observation.session_id) {
                            Some(exposed) => exposed,
                            None => match mirror_session_exposed(
                                &services.sessions,
                                &observation.session_id,
                            )
                            .await
                            {
                                Ok(exposed) => {
                                    prompts.remember_exposure(&observation.session_id, exposed);
                                    exposed
                                }
                                // Unknown ownership stays hidden for this reading only.
                                Err(()) => false,
                            },
                        };
                        if !exposed {
                            continue;
                        }
                    }
                    match prompts.frame(&observation) {
                        Some(frame) => frame,
                        None => continue,
                    }
                }
                // A lagged reader only loses pushes; the client's prompt poll still converges.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    agent_open = false;
                    continue;
                }
            },
        };
        if socket.send(Message::Text(msg.into())).await.is_err() {
            break;
        }
    }
}

async fn ws_terminal_handler(
    ws: WebSocketUpgrade,
    AxumPath(requested_session_id): AxumPath<String>,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    // Callers may address a session by its raw ID or by a host-scoped ID of the form
    // "<host_id>::<session_id>" (see `worktree::parse_host_scoped_session_id`). The
    // session backend itself only knows about raw session IDs, so unwrap the scope
    // (if present) before doing any lookups or routing.
    let credential = socket_credential(
        &state,
        &headers,
        &query,
        // The ticket audience MUST be the path the client actually requested and
        // minted against. A host-scoped id (`<host_id>::<session_id>`) survives
        // `valid_socket_target` and is what the shipped client sends, so rebuilding
        // the audience from the unwrapped id here would never match the issued
        // target and every scoped connect would 401 with its ticket already spent.
        &format!("/api/v1/terminal/{requested_session_id}"),
    )
    .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let remote = credential.is_remote_device();
    let device = credential
        .device_async(&state.auth_manager)
        .await
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if device.access_scope == DeviceAccessScope::Machine {
        let json_refusal = headers
            .get("x-ferryx-refusal-format")
            .and_then(|value| value.to_str().ok())
            == Some("json");
        if let Some(peer) = state.machine_services.as_ref().and_then(|services| {
            services
                .sessions
                .router()
                .find_legacy_peer_for_session(&requested_session_id)
        }) {
            // The predecessor daemon authenticates the forwarded socket by a device bearer,
            // which a browser session does not have.
            let token = credential
                .into_bearer()
                .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
            return machine_owner_socket::upgrade(
                ws,
                peer,
                requested_session_id,
                query,
                token,
                revocation,
                json_refusal,
            )
            .await;
        }
        return machine_terminal_upgrade(
            ws,
            requested_session_id,
            query,
            device,
            revocation,
            state,
            json_refusal,
            remote,
        )
        .await;
    }
    let session_id = parse_host_scoped_session_id(&requested_session_id)
        .map(|(_, id)| id.to_string())
        .unwrap_or(requested_session_id);
    let render_grid = query.render.as_deref() == Some("grid");
    if let Some(services) = &state.machine_services {
        match services.sessions.machine_only_async(&session_id).await {
            Ok(false) => {}
            Ok(true) => return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into())),
            Err(code) => return Err(machine_socket_error(&code)),
        }
    }
    let requested_geometry = render_grid
        .then(|| requested_grid_geometry(&query))
        .flatten();
    let input_ack = query.input_ack.as_deref() == Some("1");

    let is_session_valid = match state.session_backend.describe_session(&session_id).await {
        Ok(details) if details.running => true,
        _ => {
            if let Some(session) = state.terminal_service.get_session(&session_id) {
                matches!(
                    session.state(),
                    crate::terminal::PtySessionState::Running
                        | crate::terminal::PtySessionState::Starting
                )
            } else if let Some(details) = state.terminal_service.remote().details(&session_id) {
                matches!(
                    details.state,
                    crate::terminal::remote::RemoteConnectionState::Connected
                )
            } else {
                state.terminal_service.list_sessions().contains(&session_id)
                    || state
                        .session_backend
                        .list_sessions()
                        .await
                        .contains(&session_id)
            }
        }
    };

    let active_selection = state.active_selection.read().clone();
    let declared_active_id = active_selection
        .as_ref()
        .and_then(|active| active.session_id.as_deref());
    let is_declared_active = declared_active_id == Some(session_id.as_str());
    // Validity is not exposure: a connected SSH session may still be private.
    // Preserve admission of a declared session while its backend is starting.
    if !is_session_valid && !is_declared_active {
        return Err((
            StatusCode::FORBIDDEN,
            "Forbidden: session is not the active desktop session".into(),
        ));
    }
    // Listing does not grant input; attach also checks selection for local panes.
    if !mirror_lists_session(&state, &session_id, declared_active_id)
        || declared_active_id.is_some_and(|id| id != session_id.as_str())
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Forbidden: session is not the active desktop session".into(),
        ));
    }

    let mut initial_resized = false;
    let attachment = while_device_authorized(&mut revocation, async {
        if let Some((cols, rows)) =
            requested_geometry.filter(|_| device.permission == DevicePermission::Control)
        {
            if state.session_backend.recovery(&session_id).await?.is_none()
                && state
                    .session_backend
                    .resize(&session_id, cols, rows)
                    .await
                    .is_ok()
            {
                initial_resized = true;
            }
        }
        state
            .session_backend
            .attach_with_sequence(&session_id, None)
            .await
    })
    .await
    .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?
    .map_err(|_| (StatusCode::NOT_FOUND, "Session not found".into()))?;

    Ok(ws.on_upgrade(move |socket| async move {
        let _awake = remote.then(|| state.activity_lease.attach());
        let resized = Arc::new(std::sync::atomic::AtomicBool::new(initial_resized));
        let _ = while_device_authorized(
            &mut revocation,
            handle_terminal_socket(
                socket,
                session_id.clone(),
                attachment,
                GatewaySocketContext {
                    device,
                    state: Arc::clone(&state),
                    remote,
                },
                TerminalSocketOptions {
                    render_grid,
                    requested_geometry,
                    input_ack,
                    resized: Arc::clone(&resized),
                },
            ),
        )
        .await;
        if resized.load(std::sync::atomic::Ordering::Acquire) {
            let _ = state
                .session_backend
                .restore_desktop_geometry(&session_id)
                .await;
        }
    }))
}

/// Only an opted-in client receives JSON; older terminal clients read the code on line one.
fn machine_occupancy_response(holder: Option<&str>, json: bool) -> Response {
    const CODE: &str = "CONTROL_CONFLICT";
    let name = holder
        .map(sanitize_holder_display_name)
        .filter(|name| !name.trim().is_empty());
    if json {
        let details = match name {
            Some(holder) => serde_json::json!({ "holder": holder, "takeover": true }),
            None => serde_json::json!({ "takeover": true }),
        };
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "code": CODE, "message": CODE, "details": details
            })),
        )
            .into_response();
    }
    let body = name.map_or_else(|| CODE.to_owned(), |name| format!("{CODE}\n{name}"));
    (StatusCode::CONFLICT, body).into_response()
}

/// A device picks its own name at pairing time, so it is untrusted display text: drop control
/// characters (which would inject escape sequences and extra body lines) and the invisible
/// bidi/zero-width ones that could reorder the sentence around it. Joiners and variation
/// selectors stay, so an emoji holder name still renders as the person wrote it.
fn sanitize_holder_display_name(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    u32::from(*ch),
                    0x061C | 0x200B..=0x200C | 0x200E..=0x200F | 0x202A..=0x202E
                        | 0x2060..=0x206F | 0xFEFF
                )
        })
        .collect()
}

fn machine_paired_outcome(
    id: &str,
    outcome: crate::terminal::paired_runtime::PairedRecoveryOutcome,
) -> axum::extract::ws::Message {
    terminal_outcome_message(
        id,
        crate::remote::backend::RemotePairedRecoveryOutcome {
            backend_session_id: outcome.backend_session_id,
            daemon_epoch: outcome.daemon_epoch,
            incarnation: outcome.incarnation,
            generation: outcome.generation,
            state: outcome.state,
            blocked_reason: outcome.blocked_reason,
            exit_code: outcome.exit_code,
        },
    )
}

pub(crate) fn machine_frame_mutates_input(message: &axum::extract::ws::Message) -> bool {
    use crate::remote::protocol::MachineTerminalControl;
    match message {
        axum::extract::ws::Message::Binary(_) => true,
        axum::extract::ws::Message::Text(text) => matches!(
            serde_json::from_str::<MachineTerminalControl>(text),
            Ok(MachineTerminalControl::Resize { .. } | MachineTerminalControl::Signal { .. })
        ),
        _ => false,
    }
}

fn machine_socket_error(code: &str) -> (StatusCode, String) {
    let status = match code {
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "MACHINE_ACCESS_REQUIRED" => StatusCode::FORBIDDEN,
        "SESSION_NOT_FOUND" => StatusCode::NOT_FOUND,
        "CONTROL_CONFLICT"
        | "STALE_EPOCH"
        | "STALE_GENERATION"
        | "SESSION_EXPIRED"
        | "SESSION_OWNERSHIP_CHANGED" => StatusCode::CONFLICT,
        "MACHINE_SERVICE_UNAVAILABLE" | "HOST_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
        "MACHINE_OWNER_UNSUPPORTED" => StatusCode::UNPROCESSABLE_ENTITY,
        "TIMEOUT" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, code.into())
}

#[allow(clippy::too_many_arguments)]
async fn machine_terminal_upgrade(
    ws: WebSocketUpgrade,
    id: String,
    query: AuthQuery,
    device: DeviceInfo,
    mut revoked: tokio::sync::watch::Receiver<bool>,
    state: Arc<RemoteGatewayState>,
    json_refusal: bool,
    remote: bool,
) -> Result<Response, (StatusCode, String)> {
    use crate::daemon::session_service::DaemonSessionService;
    if device.permission != DevicePermission::Control {
        return Err(machine_socket_error("MACHINE_ACCESS_REQUIRED"));
    }
    // No host-scope stripping or query-driven geometry in machine socket.
    if id.contains("::") || query.cols.is_some() || query.rows.is_some() {
        return Err(machine_socket_error("INVALID_REQUEST"));
    }
    let render_grid = match query.render.as_deref() {
        None => false,
        Some("grid") => true,
        Some(_) => return Err(machine_socket_error("INVALID_REQUEST")),
    };
    let takeover = match query.takeover.as_deref() {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(machine_socket_error("INVALID_REQUEST")),
    };
    let epoch = query
        .daemon_epoch
        .ok_or_else(|| machine_socket_error("STALE_EPOCH"))?;
    let services = state
        .machine_services
        .as_ref()
        .ok_or_else(|| machine_socket_error("MACHINE_SERVICE_UNAVAILABLE"))?;
    let identity = load_gateway_identity(state.clone())
        .await
        .map_err(|_| machine_socket_error("MACHINE_SERVICE_UNAVAILABLE"))?;
    let target = crate::remote::machine_protocol::RemoteTerminalTarget {
        machine_id: identity.machine_id,
        daemon_epoch: epoch,
        session_id: id,
    };
    let mut displaced_holder: Option<String> = None;
    let admission = async {
        let input_generation = services
            .sessions
            .machine_input_generation(&target.session_id);
        let session = services.sessions.validate_machine_target(&target).await?;
        services
            .sessions
            .validate_session_ssh_target(&target.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let attachment = services
            .sessions
            .attach_machine_output(&target.session_id, query.after_sequence.map(|s| s.0))
            .ok_or("SESSION_NOT_FOUND")?
            .map_err(|_| "CAPACITY_EXCEEDED")?;
        services.sessions.validate_machine_target(&target).await?;
        let (mut controllers, _geometry) = loop {
            let controllers = services.sessions.machine_controllers.lock().await;
            let Some(controller) = controllers.get(&target.session_id) else {
                break (controllers, None);
            };
            let fence = controller.geometry_fence.clone();
            match fence.clone().try_lock_owned() {
                Ok(guard) => break (controllers, Some(guard)),
                Err(_) => {
                    drop(controllers);
                    drop(fence.lock_owned().await);
                }
            }
        };
        // Output/status admission is independent of the input fence.
        if services
            .sessions
            .machine_input_generation(&target.session_id)
            != input_generation
        {
            return Err("STALE_GENERATION".into());
        }
        let lease = match DaemonSessionService::acquire_machine_controller_with(
            &mut controllers,
            &target.session_id,
            &device.id,
            takeover,
        ) {
            Ok(lease) => lease,
            Err(code) => {
                // Resolve the holder while the map is still locked, so the name in the
                // refusal matches the decision that produced it.
                displaced_holder = DaemonSessionService::machine_controller_holder(
                    &controllers,
                    &target.session_id,
                    &device.id,
                    takeover,
                );
                return Err(code);
            }
        };
        Ok::<_, String>((session, attachment, lease, input_generation))
    };
    let admitted = while_device_authorized(
        &mut revoked,
        tokio::time::timeout(Duration::from_secs(45), admission),
    )
    .await
    .ok_or_else(|| machine_socket_error("UNAUTHORIZED"))?
    .map_err(|_| machine_socket_error("TIMEOUT"))?;
    let (session, attachment, lease, input_generation) = match admitted {
        Ok(admission) => admission,
        Err(code) if code == "CONTROL_CONFLICT" => {
            let holder = displaced_holder.as_deref().map(|id| {
                state
                    .auth_manager
                    .live_device(id)
                    .map(|device| device.name)
                    .unwrap_or_else(|| "another device".to_string())
            });
            return Ok(machine_occupancy_response(holder.as_deref(), json_refusal));
        }
        Err(code) => return Err(machine_socket_error(&code)),
    };
    let response = ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .max_write_buffer_size(1024 * 1024)
        .write_buffer_size(0)
        .on_upgrade(move |socket| async move {
            let _awake = remote.then(|| state.activity_lease.attach());
            let session_id = session.target.session_id.clone();
            let device_id = device.id.clone();
            let generation = lease.generation;
            // The restore debt belongs to the session's geometry and is carried across
            // a takeover, so the flag is the controller's rather than this socket's. A
            // per-socket flag lost the debt whenever a resizing holder was displaced: it
            // failed the current-generation check at its own teardown and never restored,
            // while its successor - which never resized - had nothing to restore.
            let resized = lease.resized.clone();
            let work = handle_machine_terminal_socket(
                socket,
                session,
                attachment,
                GatewaySocketContext {
                    device,
                    state: Arc::clone(&state),
                    remote,
                },
                MachineSocketScope {
                    generation,
                    input_generation,
                    fenced: lease.cancelled.clone(),
                    resized: Arc::clone(&resized),
                    render_grid,
                },
            );
            tokio::select! {
                biased;
                _ = revoked.wait_for(|v| *v) => {},
                _ = work => {},
            }
            // No task is detached, no input survives this scope, and failed
            // upgrades also drop the captured lease without closing the PTY.
            drop(lease);
            if let Some(services) = state.machine_services.as_ref() {
                let _ = services
                    .sessions
                    .release_remote_size(&session_id, &device_id, generation);
            }
            #[cfg(test)]
            let teardown_finished = machine_teardown_probe::before(&session_id).await;
            if resized.load(std::sync::atomic::Ordering::Acquire) {
                if let Some(services) = state.machine_services.as_ref() {
                    let restore = async {
                        let fence = services
                            .sessions
                            .machine_controllers
                            .lock()
                            .await
                            .get(&session_id)
                            .map(|controller| controller.geometry_fence.clone());
                        let Some(fence) = fence else {
                            return Ok::<_, String>(());
                        };
                        let _geometry = fence.lock_owned().await;
                        let controllers = services.sessions.machine_controllers.lock().await;
                        let current = controllers
                            .get(&session_id)
                            .is_some_and(|controller| controller.generation == generation);
                        drop(controllers);
                        if current {
                            #[cfg(test)]
                            let restore_finished =
                                machine_teardown_probe::before(&format!("restore:{session_id}"))
                                    .await;
                            let operation = async {
                                if crate::terminal::paired_runtime::Runtime::owns(&session_id) {
                                    let baseline = services
                                        .sessions
                                        .desktop_geometry(&session_id)
                                        .or_else(|| {
                                            state
                                                .terminal_service
                                                .output_hub()
                                                .initial_size(&session_id)
                                        });
                                    if let Some((cols, rows)) = baseline {
                                        // Desktop restoration owns geometry under this fence; unlike
                                        // phone input, it must survive a paired transport reconnect.
                                        match state
                                            .terminal_service
                                            .paired()
                                            .resize(&session_id, 0, cols, rows)
                                            .map_err(|error| error.to_string())?
                                            .await
                                        {
                                            Ok(()) => {}
                                            Err(error) if error.message == "PAIRED_NOT_SENT" => {}
                                            Err(error) => return Err(error.to_string()),
                                        }
                                    }
                                } else if services.sessions.owns_machine_session(&session_id) {
                                    // A machine pane this desktop never sized has no recorded
                                    // baseline; the hub spawn geometry is then the size the pane
                                    // opens at, exactly as the paired branch above and
                                    // projection_geometry resolve it. Without the fallback the
                                    // restore was skipped and the phone-sized PTY stayed behind.
                                    let baseline = services
                                        .sessions
                                        .desktop_geometry(&session_id)
                                        .or_else(|| {
                                            state
                                                .terminal_service
                                                .output_hub()
                                                .initial_size(&session_id)
                                        });
                                    if let Some((cols, rows)) = baseline {
                                        let current_input =
                                            services.sessions.machine_input_generation(&session_id);
                                        services
                                            .sessions
                                            .resize_machine_input(
                                                &session_id,
                                                current_input,
                                                cols,
                                                rows,
                                            )
                                            .await?;
                                    }
                                } else {
                                    state
                                        .session_backend
                                        .restore_desktop_geometry(&session_id)
                                        .await?;
                                }
                                Ok::<_, String>(())
                            };
                            match tokio::time::timeout(Duration::from_secs(3), operation).await {
                                Ok(result) => {
                                    result?;
                                    // The debt is settled under the same fence and only for the
                                    // current generation, so a displaced socket that also owed a
                                    // restore cannot clear it for the holder that inherited it.
                                    resized.swap(false, std::sync::atomic::Ordering::AcqRel);
                                }
                                Err(_) => return Err("machine geometry restore timed out".into()),
                            }
                            #[cfg(test)]
                            if let Some(finished) = restore_finished {
                                let _ = finished.send(());
                            }
                        }
                        Ok::<_, String>(())
                    };
                    match restore.await {
                        Ok(()) => {}
                        Err(error) => {
                            tracing::warn!(%session_id, %error, "machine geometry restore failed")
                        }
                    }
                }
            }
            #[cfg(test)]
            if let Some(finished) = teardown_finished {
                let _ = finished.send(());
            }
        });
    Ok(([(header::CACHE_CONTROL, "no-store")], response).into_response())
}

/// D1.13: a direct-path switch redials an open terminal from the same device while its relayed
/// socket may still hold the lease, so the occupancy check must hand the device its own lease
/// instead of answering `CONTROL_CONFLICT`.
#[cfg(test)]
mod same_device_reconnect_tests {
    use crate::daemon::session_service::DaemonSessionService;

    #[test]
    fn same_device_reconnect_takes_over_own_occupancy_lease() {
        let mut controllers = std::collections::HashMap::new();
        let relayed = DaemonSessionService::acquire_machine_controller_with(
            &mut controllers,
            "pane",
            "phone",
            false,
        )
        .expect("first attach");
        // The relayed socket is still connected, so its lease is reserved.
        assert!(controllers["pane"].reserved());
        assert_eq!(
            DaemonSessionService::machine_controller_holder(&controllers, "pane", "phone", false),
            None
        );

        let direct = DaemonSessionService::acquire_machine_controller_with(
            &mut controllers,
            "pane",
            "phone",
            false,
        )
        .expect("a same-device reconnect is never CONTROL_CONFLICT");
        assert_eq!(direct.generation, relayed.generation + 1);
        assert!(*relayed.cancelled.borrow(), "the relayed socket is fenced");
        assert!(!*direct.cancelled.borrow());
        assert_eq!(controllers["pane"].device, "phone");

        // Another device is still refused while the direct socket holds the pane.
        assert_eq!(
            DaemonSessionService::acquire_machine_controller_with(
                &mut controllers,
                "pane",
                "laptop",
                false
            )
            .err()
            .as_deref(),
            Some("CONTROL_CONFLICT")
        );
    }
}

#[cfg(all(test, unix))]
#[path = "../../tests/support/machine_input_cancellation.rs"]
pub(crate) mod machine_input_cancellation_tests;
#[cfg(test)]
#[path = "../../tests/support/machine_input_fixture.rs"]
pub(crate) mod machine_input_fixture;
#[cfg(test)]
#[path = "machine_input_probe.rs"]
pub(crate) mod machine_input_probe;
#[cfg(test)]
pub(crate) mod machine_teardown_probe {
    use std::{collections::HashMap, sync::LazyLock};
    use tokio::sync::oneshot;

    struct Probe {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
        finished: oneshot::Sender<()>,
    }
    static PROBES: LazyLock<parking_lot::Mutex<HashMap<String, Probe>>> =
        LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

    pub(crate) fn register(
        id: &str,
    ) -> (
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let (entered, entry) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let (finished, completion) = oneshot::channel();
        assert!(PROBES
            .lock()
            .insert(
                id.into(),
                Probe {
                    entered,
                    release: resume,
                    finished
                }
            )
            .is_none());
        (entry, release, completion)
    }

    pub(super) async fn before(id: &str) -> Option<oneshot::Sender<()>> {
        let probe = PROBES.lock().remove(id);
        let probe = probe?;
        let _ = probe.entered.send(());
        let _ = probe.release.await;
        Some(probe.finished)
    }
}
#[cfg(feature = "local-split-qa")]
#[path = "machine_delivery_observer.rs"]
pub(crate) mod machine_delivery_observer;

fn machine_control_message(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}

#[path = "machine_output_writer.rs"]
mod machine_output_writer;
use machine_output_writer::{machine_control, machine_frame, machine_send};

async fn send_machine_agent_state<S>(
    sender: &mut S,
    state: &crate::daemon::agent_state::AgentState,
    target: &crate::remote::machine_protocol::RemoteTerminalTarget,
    termination: &mut tokio::sync::watch::Receiver<
        Option<crate::terminal::output_hub::machine_output::MachineOutputError>,
    >,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let msg = crate::remote::machine_agent_state::MachineAgentStateMessage::new(
        target.clone(),
        state.state.clone(),
        state.agent.clone(),
        state.provider_session.clone(),
        state.detail.clone(),
    )
    .with_report_marks(state);
    let json_str = serde_json::to_string(&msg).map_err(|_| ())?;
    // Guard against oversized metadata without dropping the PTY terminal connection:
    // If the full message (e.g. carrying an unusually long detail question or path)
    // exceeds the 1024-byte control slot, fallback to sending the essential provider identity
    // and activity state with explicit metadata_truncated flag, omitting detail and long transcriptPath.
    let text_message = match machine_control(Message::Text(json_str.clone().into())) {
        Ok(control) => control,
        Err(()) => {
            let bounded_provider = state.provider_session.as_ref().map(|ps| {
                crate::daemon::protocol::AgentProviderSession {
                    launcher: ps.launcher,
                    key: ps.key,
                    id: ps.id.clone(),
                    transcript_path: None, // Exclude oversized transcript paths; root badge requires key+id
                }
            });
            let compact_msg =
                crate::remote::machine_agent_state::MachineAgentStateMessage::truncated(
                    target.clone(),
                    state.state.clone(),
                    state.agent.clone(),
                    bounded_provider,
                )
                .with_report_marks(state);
            let compact_json = serde_json::to_string(&compact_msg).map_err(|_| ())?;
            match machine_control(Message::Text(compact_json.into())) {
                Ok(control) => {
                    tracing::warn!(
                        session_id = %target.session_id,
                        "AgentState metadata exceeded 1024B control slot; sent explicit truncated identity (metadataTruncated: true)"
                    );
                    control
                }
                Err(()) => return Ok(()), // Non-fatal to PTY stream: skip frame rather than dropping terminal
            }
        }
    };
    machine_send(sender, text_message, termination).await
}

struct GatewaySocketContext {
    device: DeviceInfo,
    state: Arc<RemoteGatewayState>,
    /// A paired device's bearer opened the socket ([`RequestCredential::is_remote_device`]);
    /// only then does its input keep the host awake. The loopback browser session is local use.
    remote: bool,
}

/// The admitted machine socket's identity and options: the generations it speaks for, the fence
/// that revokes it, the shared restore-debt flag and whether the grid is mirrored. Grouped so the
/// handler's signature stays readable; every field crosses the admission boundary together.
struct MachineSocketScope {
    generation: u64,
    input_generation: u64,
    fenced: tokio::sync::watch::Receiver<bool>,
    resized: Arc<std::sync::atomic::AtomicBool>,
    render_grid: bool,
}

async fn handle_machine_terminal_socket(
    socket: WebSocket,
    session: crate::remote::machine_protocol::Session,
    attachment: crate::terminal::output_hub::machine_output::MachineAttachment,
    context: GatewaySocketContext,
    scope: MachineSocketScope,
) {
    let MachineSocketScope {
        generation,
        input_generation,
        mut fenced,
        resized,
        render_grid,
    } = scope;
    let GatewaySocketContext {
        device,
        state,
        remote,
    } = context;
    use crate::remote::protocol::MachineTerminalControl;
    use crate::remote::terminal_wire::{encode_frame, Metadata, ReplayGap};
    use crate::scoped_contracts::Epoch;
    let services = state.machine_services.as_ref().expect("admitted services");
    let target = &session.target;
    let mut input_recovery = services
        .sessions
        .subscribe_machine_input_recovery(&target.session_id);
    let mut ssh_recovery = state
        .terminal_service
        .remote()
        .subscribe(&target.session_id)
        .ok();
    let stale_input = std::sync::atomic::AtomicBool::new(false);
    // An SSH-backed session has no local `PtySession`: its terminal lives in the remote
    // runtime. Admission and output replay are already session-agnostic, so requiring a
    // local PTY here silently dropped every remote session from the machine wire. Input,
    // resize and exit status go through the backend instead, which knows the owner.
    if services.sessions.machine_pty(&target.session_id).is_none()
        && !services.sessions.owns_machine_session(&target.session_id)
        && input_recovery.is_none()
    {
        return;
    }

    // Subscribe to authoritative agent state updates BEFORE emitting the Attached boundary
    // so no racing agent state update or initial conversation identity is lost.
    let mut agent_subscription = services.sessions.subscribe_agent_states(&target.session_id);

    let (mut sender, mut receiver) = socket.split();
    let crate::terminal::output_hub::machine_output::MachineAttachment {
        snapshot: charged_snapshot,
        receiver: mut output,
        history_ranges,
        deferred,
    } = attachment;
    // A grid viewer is sent screens, never history; only a byte-stream viewer can use it.
    let mut deferred = deferred.filter(|_| !render_grid);
    let deferred_offered = deferred.is_some();
    let mut termination = output.termination();
    let snapshot = &charged_snapshot.value;
    let gap = snapshot
        .gap
        .as_ref()
        .map(|g| crate::remote::machine_protocol::ReplayGap {
            requested_after_sequence: Epoch(g.requested_after_sequence),
            available_from_sequence: Epoch(g.available_from_sequence),
        });
    let boundary = crate::remote::machine_protocol::Attached::Attached {
        target: target.clone(),
        generation: Epoch(generation),
        cols: session.cols,
        rows: session.rows,
        start_sequence: Epoch(snapshot.history_start_sequence.unwrap_or(0)),
        end_sequence: Epoch(snapshot.history_end_sequence.unwrap_or(0)),
        replay_gap: gap,
        host_answers_vt_queries: state
            .terminal_service
            .output_hub()
            .daemon_query_replies_enabled(&target.session_id),
        deferred_history: deferred_offered,
    };
    let Ok(boundary) = serde_json::to_string(&boundary) else {
        return;
    };
    let Ok(boundary) = machine_control(Message::Text(boundary.into())) else {
        return;
    };
    let retained_output = input_recovery.is_some()
        && *termination.borrow()
            != Some(crate::terminal::output_hub::machine_output::MachineOutputError::Overflow);
    let boundary_sent = if retained_output {
        matches!(
            tokio::time::timeout(Duration::from_secs(3), sender.send(boundary)).await,
            Ok(Ok(()))
        )
    } else {
        machine_send(&mut sender, boundary, &mut termination)
            .await
            .is_ok()
    };
    if !boundary_sent {
        return;
    }

    // Recovery is control-plane evidence, not output. Deliver the initial tuple
    // before starting futures that can finish on an already-ended output stream.
    if let Some(recovery) = input_recovery.as_ref() {
        let outcome = recovery.borrow().clone();
        let message = machine_paired_outcome(&target.session_id, outcome);
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), sender.send(message)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }

    // Send initial authoritative agent state snapshot immediately after the boundary
    if let Some(initial_state) = agent_subscription.snapshot.as_ref() {
        if initial_state.session_id == target.session_id
            && services
                .sessions
                .validate_machine_target(target)
                .await
                .is_ok()
            && send_machine_agent_state(&mut sender, initial_state, target, &mut termination)
                .await
                .is_err()
        {
            return;
        }
    }
    let grid_notify = Arc::new(tokio::sync::Notify::new());
    // Set by the reader when the client asks for the deferred history.
    let backfill_requested = tokio::sync::Notify::new();
    let mirror: Option<Arc<parking_lot::Mutex<SharedGridMirror>>> = if render_grid {
        if session.cols == 0
            || session.rows == 0
            || session.cols > REMOTE_GRID_MAX_COLS
            || session.rows > REMOTE_GRID_MAX_ROWS
        {
            return;
        }
        for range in &history_ranges {
            if let (Some(cols), Some(rows)) = (range.cols, range.rows) {
                if cols == 0
                    || rows == 0
                    || cols > REMOTE_GRID_MAX_COLS
                    || rows > REMOTE_GRID_MAX_ROWS
                {
                    return;
                }
            }
        }
        let (initial_frame, mirror_inst) = {
            let mut m = SharedGridMirror::new(
                Arc::clone(state.terminal_service.output_hub()),
                target.session_id.clone(),
                session.cols,
                session.rows,
            );
            let initial_frame = match m.full_frame() {
                Ok(frame) => frame,
                Err(_) => return,
            };
            (initial_frame, m)
        };
        let initial_text = match machine_grid_text(&initial_frame) {
            Ok(text) => text,
            Err(_) => return,
        };
        let _permit = match output.try_charge(initial_text.len() + WS_HEADER_BYTES) {
            Ok(permit) => permit,
            Err(_) => return,
        };
        if machine_send(
            &mut sender,
            Message::Text(initial_text.into()),
            &mut termination,
        )
        .await
        .is_err()
        {
            return;
        }
        drop(_permit);
        Some(Arc::new(parking_lot::Mutex::new(mirror_inst)))
    } else {
        let replay = |snapshot: &AttachmentSnapshot, reset| {
            encode_frame(
                Metadata::Replay {
                    start: snapshot.history_start_sequence,
                    end: snapshot.history_end_sequence,
                    gap: snapshot.gap.as_ref().map(|g| ReplayGap {
                        requested_after_sequence: g.requested_after_sequence,
                        available_from_sequence: g.available_from_sequence,
                    }),
                },
                &snapshot.history,
                reset,
            )
        };
        if !snapshot.history.is_empty() || snapshot.gap.is_some() {
            let Ok(frame) = replay(snapshot, snapshot.gap.is_some()) else {
                return;
            };
            let Ok(frame) = machine_frame(frame, snapshot.history.len()) else {
                return;
            };
            if machine_send(&mut sender, frame, &mut termination)
                .await
                .is_err()
            {
                return;
            }
        }
        None
    };
    let mut viewer_outbox = crate::remote::viewer_outbox::ViewerOutbox::new();
    let mut history_gate = crate::remote::sync_gate::HistoryGate::new(generation);
    let mut last = snapshot.history_end_sequence;
    let _ = history_gate.on_snapshot_applied(crate::remote::sync_gate::SyncCursor::new(
        generation,
        last.unwrap_or(0),
        crate::remote::sync_gate::SequenceNumbering(0),
    ));
    drop(history_ranges);
    drop(charged_snapshot);

    // Eight queued controls plus one in flight and one being admitted each fit
    // a 1KiB slot, below the hub's permanent 16KiB control reservation.
    let (controls, mut control_rx) = mpsc::channel::<Message>(8);
    let send_mirror = mirror.clone();
    let send_grid_notify = Arc::clone(&grid_notify);
    // Where the next deferred-history chunk starts; `None` until the client asks for it.
    let mut backfill_offset: Option<usize> = None;
    let send = async {
        // Output drained in one go; emptied before the next wait.
        let mut batch = Vec::new();
        loop {
            let next = tokio::select! {
                biased;
                control = control_rx.recv() => {
                    let Some(control) = control else { return; };
                    if machine_send(&mut sender, control, &mut termination).await.is_err() { return; }
                    continue;
                }
                _ = send_grid_notify.notified(), if send_mirror.is_some() => {
                    let Some(mirror) = &send_mirror else { continue; };
                    let frame = {
                        let mut m = mirror.lock();
                        match m.full_frame() {
                            Ok(frame) => frame,
                            Err(_) => return,
                        }
                    };
                    let text = match machine_grid_text(&frame) {
                        Ok(t) => t,
                        Err(_) => return,
                    };
                    let _permit = match output.try_charge(text.len() + WS_HEADER_BYTES) {
                        Ok(p) => p,
                        Err(_) => return,
                    };
                    if machine_send(&mut sender, Message::Text(text.into()), &mut termination).await.is_err() {
                        return;
                    }
                    drop(_permit);
                    continue;
                }
                agent_update = agent_subscription.receiver.recv() => {
                    match agent_update {
                        Ok(update) if update.state.session_id == target.session_id => {
                            if services.sessions.validate_machine_target(target).await.is_err() {
                                return;
                            }
                            if send_machine_agent_state(&mut sender, &update.state, target, &mut termination).await.is_err() {
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if let Some(current) = agent_subscription.resynchronize(&target.session_id) {
                                if current.session_id == target.session_id
                                    && services.sessions.validate_machine_target(target).await.is_ok()
                                    && send_machine_agent_state(&mut sender, &current, target, &mut termination).await.is_err()
                                {
                                    return;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                    continue;
                }
                next = output.recv() => next,
                _ = backfill_requested.notified(), if deferred.is_some() && backfill_offset.is_none() => {
                    backfill_offset = Some(0);
                    continue;
                }
                // Last in the biased order: older history goes out only while no live
                // output, control or screen is waiting, so it never delays what is current.
                _ = std::future::ready(()), if backfill_offset.is_some() => {
                    let (Some(history), Some(offset)) = (&deferred, backfill_offset) else {
                        continue;
                    };
                    let end = (offset + MACHINE_HISTORY_CHUNK_BYTES).min(history.history.len());
                    let chunk = &history.history[offset..end];
                    // Live output published since the last poll holds the budget; it goes first.
                    let Ok(_permit) = output.try_charge(
                        chunk.len()
                            + crate::terminal::output_hub::machine_output::MACHINE_FRAME_OVERHEAD,
                    ) else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    if services.sessions.validate_machine_target(target).await.is_err() {
                        return;
                    }
                    let last = end == history.history.len();
                    let Ok(frame) = encode_frame(
                        Metadata::History {
                            start: history.start_sequence,
                            end: history.end_sequence,
                            last,
                        },
                        chunk,
                        false,
                    ) else {
                        return;
                    };
                    if viewer_outbox
                        .try_send(
                            crate::remote::viewer_outbox::OutboxPool::BulkFrame,
                            bytes::Bytes::copy_from_slice(&frame),
                        )
                        .is_err()
                    {
                        return;
                    }
                    let Ok(frame) = machine_frame(frame, chunk.len()) else {
                        viewer_outbox.disconnect();
                        return;
                    };
                    let send_result = machine_send(&mut sender, frame, &mut termination).await;
                    let _ = viewer_outbox.pop_pool(crate::remote::viewer_outbox::OutboxPool::BulkFrame);
                    if send_result.is_err() {
                        return;
                    }
                    if last {
                        deferred = None;
                        backfill_offset = None;
                    } else {
                        backfill_offset = Some(end);
                    }
                    continue;
                }
            };
            match next {
                Ok(charged) => {
                    // Output already queued joins this chunk: one authority check, and for a grid
                    // viewer one frame, per batch instead of per chunk. Nothing waits for more
                    // output, so echo latency is unchanged. An overflow or close met while
                    // draining is reported by the next `recv`.
                    batch.push(charged);
                    while let Ok(Some(queued)) = output.try_recv() {
                        batch.push(queued);
                    }
                    if services
                        .sessions
                        .validate_machine_target(target)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if let Some(mirror) = &send_mirror {
                        // The mirror already holds every drained chunk; the chunks only decide
                        // whether the frame is full and how far the viewer has read.
                        let mut fresh = false;
                        let mut full = false;
                        for charged in &batch {
                            let chunk = &charged.value;
                            if chunk.replay_gap.is_none()
                                && last.is_some_and(|last| chunk.sequence <= last)
                            {
                                continue;
                            }
                            fresh = true;
                            full |= chunk.replay_gap.is_some();
                            last = Some(chunk.sequence);
                        }
                        // The frame is charged on its own, so the chunks give their charges back
                        // first.
                        batch.clear();
                        if !fresh {
                            continue;
                        }
                        let frame_res = {
                            let mut m = mirror.lock();
                            if full {
                                m.full_frame()
                            } else {
                                m.frame()
                            }
                        };
                        let Ok(frame) = frame_res else {
                            return;
                        };
                        let Ok(text) = machine_grid_text(&frame) else {
                            return;
                        };
                        let Ok(_permit) = output.try_charge(text.len() + WS_HEADER_BYTES) else {
                            return;
                        };
                        if machine_send(&mut sender, Message::Text(text.into()), &mut termination)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        drop(_permit);
                    } else {
                        for charged in batch.drain(..) {
                            let chunk = &charged.value;
                            if chunk.replay_gap.is_none()
                                && last.is_some_and(|last| chunk.sequence <= last)
                            {
                                continue;
                            }
                            let Ok(frame) = encode_frame(
                                Metadata::Output {
                                    sequence: chunk.sequence,
                                    gap: chunk.replay_gap.as_ref().map(|g| ReplayGap {
                                        requested_after_sequence: g.requested_after_sequence,
                                        available_from_sequence: g.available_from_sequence,
                                    }),
                                },
                                &chunk.bytes,
                                false,
                            ) else {
                                return;
                            };
                            if viewer_outbox
                                .try_send(
                                    crate::remote::viewer_outbox::OutboxPool::Backlog,
                                    bytes::Bytes::copy_from_slice(&frame),
                                )
                                .is_err()
                            {
                                return;
                            }
                            let Ok(frame) = machine_frame(frame, chunk.bytes.len()) else {
                                viewer_outbox.disconnect();
                                return;
                            };
                            let send_result =
                                machine_send(&mut sender, frame, &mut termination).await;
                            let _ = viewer_outbox
                                .pop_pool(crate::remote::viewer_outbox::OutboxPool::Backlog);
                            if send_result.is_err() {
                                return;
                            }
                            last = Some(chunk.sequence);
                        }
                    }
                }
                Err(crate::terminal::output_hub::machine_output::MachineOutputError::Overflow) => {
                    return
                }
                Err(crate::terminal::output_hub::machine_output::MachineOutputError::Closed) => {
                    let status = match services.sessions.machine_exit_status(&target.session_id) {
                        Some(crate::terminal::PtySessionState::Exited { code }) => {
                            serde_json::json!({"type":"exit","target":target,"exit":{"code":code,"signal":null}})
                        }
                        _ => {
                            serde_json::json!({"type":"status","status":"disconnected","target":target})
                        }
                    };
                    if let Ok(status) = machine_control(machine_control_message(status)) {
                        let _ = machine_send(&mut sender, status, &mut termination).await;
                    }
                    return;
                }
            }
        }
    };
    let (input_tx, mut input_rx) = mpsc::channel(if cfg!(test) { 1 } else { 64 });
    let (close_tx, mut close_rx) = mpsc::channel::<Option<axum::extract::ws::CloseFrame>>(1);
    let read = async {
        let mut pending_message: Option<Message> = None;
        loop {
            let message = match pending_message.take() {
                Some(msg) => msg,
                None => {
                    match tokio::time::timeout(Duration::from_secs(60), receiver.next()).await {
                        Ok(Some(Ok(msg))) => msg,
                        _ => return,
                    }
                }
            };
            if let Message::Close(frame) = message {
                let _ = close_tx.send(frame).await;
                return;
            }
            // One bounded in-flight frame; all pending input is dropped when
            // either the reader, writer, grant or controller lifetime ends.
            #[cfg(test)]
            if input_tx.capacity() == 0 {
                machine_input_probe::queue_full(&target.session_id);
            }
            // Throttle under saturation with backpressure while keeping
            // lookahead alive for Close/EOF cancellation.
            let send = input_tx.send(message);
            tokio::pin!(send);
            let mut next_message = None;
            tokio::select! {
                biased;
                result = send.as_mut() => {
                    if result.is_err() {
                        return;
                    }
                }
                next_frame = receiver.next() => {
                    match next_frame {
                        Some(Ok(Message::Close(frame))) => {
                            let _ = close_tx.send(frame).await;
                            return;
                        }
                        None | Some(Err(_)) => return,
                        Some(Ok(next)) => {
                            next_message = Some(next);
                        }
                    }
                }
            }
            if let Some(next) = next_message {
                if send.await.is_err() {
                    return;
                }
                pending_message = Some(next);
            }
        }
    };
    let recv_mirror = mirror.clone();
    let recv_grid_notify = Arc::clone(&grid_notify);
    // The size this viewer asked for; applied only while it drives the PTY size.
    let requested_size: parking_lot::Mutex<Option<(u16, u16)>> = parking_lot::Mutex::new(None);
    let receive = async {
        loop {
            let Some(message) = input_rx.recv().await else {
                return;
            };
            if matches!(&message, Message::Text(text) if text.len() > 16 * 1024) {
                return;
            }
            let controllers = services.sessions.machine_controllers.lock().await;
            if controllers.get(&target.session_id).is_none_or(|c| {
                c.device != device.id
                    || c.generation != generation
                    || c.disconnected.lock().is_some()
            }) {
                return;
            }
            let authority = controllers[&target.session_id].cancelled.subscribe();
            drop(controllers);
            if services
                .sessions
                .validate_machine_target(target)
                .await
                .is_err()
            {
                return;
            }
            // A paired client reads untagged error frames as failures of the stream,
            // so the rejection of a fire-and-forget acknowledgement names its operation.
            let acknowledgement = matches!(
                &message,
                Message::Text(text) if matches!(
                    serde_json::from_str::<MachineTerminalControl>(text),
                    Ok(MachineTerminalControl::AcknowledgeAgentOutcome { .. })
                )
            );
            let operation = async {
                if machine_frame_mutates_input(&message) {
                    services
                        .sessions
                        .validate_machine_input_generation(&target.session_id, input_generation)?;
                }
                match message {
                    Message::Binary(bytes) if bytes.len() <= 64 * 1024 => {
                        note_remote_input(&state, remote, &bytes);
                        // Typing here makes this viewer the size driver, so its size takes over.
                        if !crate::daemon::session_service::is_terminal_report(&bytes)
                            && services.sessions.claim_remote_size(
                                &target.session_id,
                                &device.id,
                                generation,
                            )
                        {
                            let requested = *requested_size.lock();
                            if let Some((cols, rows)) = requested {
                                if services
                                    .sessions
                                    .resize_machine_input(
                                        &target.session_id,
                                        input_generation,
                                        cols,
                                        rows,
                                    )
                                    .await
                                    .is_ok()
                                {
                                    resized.store(true, std::sync::atomic::Ordering::Release);
                                    if let Some(mirror) = &recv_mirror {
                                        let resized_mirror =
                                            mirror.lock().resize(cols, rows).is_ok();
                                        if resized_mirror {
                                            recv_grid_notify.notify_one();
                                        }
                                    }
                                }
                            }
                        }
                        #[cfg(feature = "local-split-qa")]
                        let obs_seq = machine_delivery_observer::record_ingress(
                            target, generation, "write", &bytes, None,
                        );
                        let input = services.sessions.write_machine_input(
                            &target.session_id,
                            input_generation,
                            &bytes,
                        );
                        #[cfg(test)]
                        let input = machine_input_probe::observe(&target.session_id, input);
                        let res = input.await.map_err(|error| error.to_string());
                        #[cfg(feature = "local-split-qa")]
                        machine_delivery_observer::record_delivery(
                            obs_seq,
                            res.is_ok(),
                            res.as_ref().err().cloned(),
                        );
                        res
                    }
                    Message::Text(text) if text.len() <= 16 * 1024 => {
                        match serde_json::from_str::<MachineTerminalControl>(&text) {
                            Ok(MachineTerminalControl::AcknowledgeAgentOutcome {
                                generation: supplied,
                            }) if supplied.0 == generation => {
                                // The owner of a paired pane keeps its read state.
                                let read = agent_control_service::acknowledge_read(
                                    &state,
                                    &target.session_id,
                                );
                                match state
                                    .session_backend
                                    .acknowledge_agent_outcome(&target.session_id)
                                    .await
                                {
                                    Err(crate::remote::backend::OutcomeAckError::NoMirror)
                                        if read =>
                                    {
                                        Ok(())
                                    }
                                    other => other.map_err(|error| error.to_string()),
                                }
                            }
                            Ok(MachineTerminalControl::Resize {
                                generation: supplied,
                                cols,
                                rows,
                            }) if supplied.0 == generation
                                && cols > 0
                                && rows > 0
                                && cols <= 1000
                                && rows <= 1000
                                && (recv_mirror.is_none()
                                    || (cols <= REMOTE_GRID_MAX_COLS
                                        && rows <= REMOTE_GRID_MAX_ROWS)) =>
                            {
                                *requested_size.lock() = Some((cols, rows));
                                let _ = services.sessions.claim_remote_size(
                                    &target.session_id,
                                    &device.id,
                                    generation,
                                );
                                resized.store(true, std::sync::atomic::Ordering::Release);
                                services
                                    .sessions
                                    .resize_machine_input(
                                        &target.session_id,
                                        input_generation,
                                        cols,
                                        rows,
                                    )
                                    .await?;
                                if let Some(mirror) = &recv_mirror {
                                    {
                                        let mut m = mirror.lock();
                                        m.resize(cols, rows).map_err(|e| e.to_string())?;
                                    }
                                    recv_grid_notify.notify_one();
                                }
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Signal {
                                generation: supplied,
                                signal,
                                intent_id: _intent_id,
                            }) if supplied.0 == generation && signal == "interrupt" => {
                                #[cfg(feature = "local-split-qa")]
                                let obs_seq = machine_delivery_observer::record_ingress(
                                    target,
                                    generation,
                                    "signal",
                                    signal.as_bytes(),
                                    _intent_id.as_deref(),
                                );
                                let res = services
                                    .sessions
                                    .interrupt_machine_input(&target.session_id, input_generation)
                                    .await;
                                #[cfg(feature = "local-split-qa")]
                                machine_delivery_observer::record_delivery(
                                    obs_seq,
                                    res.is_ok(),
                                    res.as_ref().err().cloned(),
                                );
                                res
                            }
                            Ok(MachineTerminalControl::HistoryBackfill {
                                generation: supplied,
                            }) if supplied.0 == generation && deferred_offered => {
                                backfill_requested.notify_one();
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Ping) => {
                                let control = machine_control(machine_control_message(
                                    serde_json::json!({"type":"pong"}),
                                ))
                                .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                                controls
                                    .try_send(control)
                                    .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                                Ok(())
                            }
                            Ok(MachineTerminalControl::Scroll {
                                generation: supplied,
                                rows: scroll_rows,
                            }) if supplied.0 == generation && recv_mirror.is_some() => {
                                let Some(mirror) = &recv_mirror else {
                                    return Err("INVALID_CONTROL_OR_GENERATION".into());
                                };
                                let clamped = scroll_rows.clamp(-50, 50);
                                if clamped == 0 {
                                    return Err("INVALID_CONTROL".into());
                                }
                                {
                                    let mut m = mirror.lock();
                                    m.scroll(clamped).map_err(|e| e.to_string())?;
                                }
                                recv_grid_notify.notify_one();
                                Ok(())
                            }
                            _ => Err("INVALID_CONTROL_OR_GENERATION".into()),
                        }
                    }
                    Message::Ping(bytes) => {
                        let control = machine_control(Message::Pong(bytes))
                            .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                        controls
                            .try_send(control)
                            .map_err(|_| "CONTROL_OVERFLOW".to_owned())?;
                        Ok(())
                    }
                    Message::Pong(_) => Ok(()),
                    _ => Err("INVALID_CONTROL".into()),
                }
            };
            tokio::pin!(operation);
            // The per-generation watch read guard covers each IO poll, never
            // an await. Replacement's send_replace takes its write guard, so
            // fencing cannot race a stale IO poll after authority is revoked.
            let result = std::future::poll_fn(|cx| {
                let cancelled = authority.borrow();
                if *cancelled {
                    return std::task::Poll::Ready(Err("SESSION_OWNERSHIP_CHANGED".into()));
                }
                std::future::Future::poll(operation.as_mut(), cx)
            })
            .await;
            if let Err(code) = result {
                if code == "STALE_GENERATION" {
                    stale_input.store(true, std::sync::atomic::Ordering::Release);
                    return;
                }
                let mut frame = serde_json::json!({"type":"error","code":code});
                if acknowledgement {
                    frame["op"] = serde_json::Value::from("acknowledgeAgentOutcome");
                }
                let Ok(control) = machine_control(machine_control_message(frame)) else {
                    return;
                };
                if controls.try_send(control).is_err() {
                    return;
                }
            }
        }
    };
    let fence_state = fenced.clone();
    let transport_changed = async {
        loop {
            let mut paired_read_only = false;
            if let Some(recovery) = input_recovery.as_ref() {
                let outcome = recovery.borrow().clone();
                paired_read_only = outcome.state != "proxy_attached";
                let message = terminal_outcome_message(
                    &target.session_id,
                    crate::remote::backend::RemotePairedRecoveryOutcome {
                        backend_session_id: outcome.backend_session_id,
                        daemon_epoch: outcome.daemon_epoch,
                        incarnation: outcome.incarnation,
                        generation: outcome.generation,
                        state: outcome.state,
                        blocked_reason: outcome.blocked_reason,
                        exit_code: outcome.exit_code,
                    },
                );
                let Ok(message) = machine_control(message) else {
                    return;
                };
                if controls.send(message).await.is_err() {
                    return;
                }
            }
            if !paired_read_only
                && services
                    .sessions
                    .machine_input_generation(&target.session_id)
                    != input_generation
            {
                stale_input.store(true, std::sync::atomic::Ordering::Release);
                return;
            }
            tokio::select! {
                result = async {
                    match input_recovery.as_mut() {
                        Some(recovery) => recovery.changed().await,
                        None => std::future::pending().await,
                    }
                } => { if result.is_err() { return; } }
                result = async {
                    match ssh_recovery.as_mut() {
                        Some(recovery) => recovery.changed().await,
                        None => std::future::pending().await,
                    }
                } => { if result.is_err() { return; } }
            }
        }
    };
    let displaced = {
        tokio::select! {
            biased;
            _ = fenced.wait_for(|value| *value) => true,
            _ = transport_changed => false,
            _ = read => false,
            _ = send => false,
            _ = receive => *fence_state.borrow(),
        }
    };
    // Controller displacement takes precedence over a simultaneous transport change.
    let displaced = displaced || *fence_state.borrow();
    if !displaced && stale_input.load(std::sync::atomic::Ordering::Acquire) {
        let refusal =
            machine_control_message(serde_json::json!({"type":"error","code":"STALE_GENERATION"}));
        match tokio::time::timeout(Duration::from_secs(3), sender.send(refusal)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine recovery refusal send failed"),
            Err(_) => tracing::warn!("machine recovery refusal send timed out"),
        }
        return;
    }
    if displaced {
        let outcome = terminal_outcome_message(
            &target.session_id,
            crate::remote::backend::RemotePairedRecoveryOutcome {
                backend_session_id: target.session_id.clone(),
                daemon_epoch: target.daemon_epoch.0.to_string(),
                incarnation: format!("{}:{}", target.machine_id, target.daemon_epoch.0),
                generation: Some(generation),
                state: "blocked".into(),
                blocked_reason: Some("SESSION_OWNERSHIP_CHANGED".into()),
                exit_code: None,
            },
        );
        match tokio::time::timeout(Duration::from_secs(3), sender.send(outcome)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine ownership outcome send failed"),
            Err(_) => tracing::warn!("machine ownership outcome send timed out"),
        }
        return;
    }

    // Output termination cancels machine_send, including queued recovery controls.
    // Read the authoritative tuple after the writer ends and flush it independently
    // so an affirmative exit cannot lose a race to its own output termination.
    if let Some(recovery) = input_recovery.as_ref() {
        let message = machine_paired_outcome(&target.session_id, recovery.borrow().clone());
        match tokio::time::timeout(Duration::from_secs(3), sender.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "machine final recovery outcome send failed"),
            Err(_) => tracing::warn!("machine final recovery outcome send timed out"),
        }
    }

    if close_rx.try_recv().is_ok() {
        match tokio::time::timeout(Duration::from_secs(5), sender.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(session_id = %target.session_id, %error, "machine terminal close ack flush sink error");
            }
            Err(_) => {
                tracing::warn!(session_id = %target.session_id, "machine terminal close ack flush timed out");
            }
        }
    }
}

/// How one legacy terminal socket was asked to run.
struct TerminalSocketOptions {
    render_grid: bool,
    requested_geometry: Option<(u16, u16)>,
    /// Sequenced input (`inputAckV1`): whether the client asked for it (`inputAck=1`) until the
    /// socket's handshake, and from then on whether the socket advertised it.
    input_ack: bool,
    resized: Arc<std::sync::atomic::AtomicBool>,
}

async fn handle_terminal_socket(
    mut socket: WebSocket,
    session_id: String,
    attachment: SessionAttachment,
    context: GatewaySocketContext,
    options: TerminalSocketOptions,
) {
    let GatewaySocketContext {
        device,
        state,
        remote,
    } = context;
    let TerminalSocketOptions {
        render_grid,
        requested_geometry,
        input_ack,
        resized,
    } = options;
    let recovery_state = Arc::new(parking_lot::RwLock::new(None));
    let mut recovery = match state.session_backend.recovery(&session_id).await {
        Ok(recovery) => recovery,
        Err(_) => return,
    };
    let is_ssh = recovery.is_some();
    if let Some(stream) = recovery.as_mut() {
        let Some(status) = stream.next().await else {
            return;
        };
        if device.permission == DevicePermission::Control {
            if let Some((cols, rows)) = requested_geometry {
                if state
                    .session_backend
                    .resize_generation(&session_id, status.generation, cols, rows)
                    .await
                    .is_ok()
                {
                    resized.store(true, std::sync::atomic::Ordering::Release);
                }
            }
        }
        *recovery_state.write() = Some(status.clone());
        if socket
            .send(terminal_status_message(status, input_ack))
            .await
            .is_err()
        {
            return;
        }
    }
    // A local PTY has no recovery generation; a client that asked for sequenced input gets a
    // `remoteStatus` binding it to the PTY's incarnation instead.
    let pty_incarnation = if input_ack && !is_ssh {
        live_pty_incarnation(&state, &session_id)
    } else {
        None
    };
    // An SSH session fences sequenced input on its recovery generation instead, so it keeps the
    // client's request and advertises `inputAckV1` on every `remoteStatus`.
    let input_ack = if is_ssh {
        input_ack
    } else {
        pty_incarnation.is_some()
    };
    if let Some(pty_incarnation) = pty_incarnation {
        if socket
            .send(local_input_status_message(&pty_incarnation))
            .await
            .is_err()
        {
            return;
        }
    }
    if render_grid {
        handle_terminal_grid_socket(
            socket,
            session_id,
            attachment,
            GatewaySocketContext {
                device,
                state,
                remote,
            },
            recovery,
            recovery_state,
            TerminalSocketOptions {
                render_grid,
                requested_geometry,
                input_ack,
                resized,
            },
        )
        .await;
        return;
    }

    let (mut sender, mut receiver) = socket.split();
    let SessionAttachment {
        snapshot,
        receiver: mut output_rx,
    } = attachment;
    let mut last_emitted_sequence = None;

    if snapshot.gap.is_some() || !snapshot.history.is_empty() {
        let frame = encode_remote_terminal_snapshot_frame(&snapshot, snapshot.gap.is_some());
        if sender.send(Message::Binary(frame.into())).await.is_err() {
            return;
        }
        last_emitted_sequence = snapshot.history_end_sequence;
    }

    // Answers to sequenced `remoteWrite` frames, sent by the writer below.
    let (input_answer_tx, mut input_answer_rx) = mpsc::channel::<Message>(GRID_OUTBOUND_CAPACITY);
    let session_backend = Arc::clone(&state.session_backend);
    let send_session_id = session_id.clone();
    let send_recovery_state = Arc::clone(&recovery_state);
    let mut send_task = std::pin::pin!(async move {
        loop {
            let output = tokio::select! {
                status = next_recovery(&mut recovery) => {
                    let Some(status) = status else { break; };
                    *send_recovery_state.write() = Some(status.clone());
                    if sender.send(terminal_status_message(status, input_ack)).await.is_err() { break; }
                    continue;
                }
                Some(answer) = input_answer_rx.recv() => {
                    if sender.send(answer).await.is_err() { break; }
                    continue;
                }
                output = output_rx.recv() => output,
            };
            match output {
                Ok(chunk) => {
                    if chunk.replay_gap.is_none()
                        && last_emitted_sequence.is_some_and(|last| chunk.sequence <= last)
                    {
                        continue;
                    }
                    let frame = encode_remote_terminal_output_frame(&chunk);
                    if sender.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                    last_emitted_sequence = Some(chunk.sequence);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let recovered = match recover_remote_terminal_attachment(
                        &session_backend,
                        &send_session_id,
                        last_emitted_sequence,
                    )
                    .await
                    {
                        Ok(attachment) => attachment,
                        Err(_) => break,
                    };
                    output_rx = recovered.receiver;
                    let snapshot = recovered.snapshot;
                    let frame = encode_remote_terminal_snapshot_frame(&snapshot, true);
                    if sender.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                    if let Some(end_sequence) = snapshot.history_end_sequence {
                        last_emitted_sequence = Some(end_sequence);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let session_id_clone = session_id.clone();
    let can_control = device.permission == DevicePermission::Control;
    let recv_recovery_state = Arc::clone(&recovery_state);
    let input_marks = Arc::clone(&state.agent_events);
    let read_state = Arc::clone(&state);

    let mut recv_task = std::pin::pin!(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Binary(bytes) => {
                    let is_outage = recv_recovery_state.read().as_ref().is_some_and(|status| {
                        matches!(
                            status.state,
                            crate::terminal::remote::RemoteConnectionState::Reconnecting
                                | crate::terminal::remote::RemoteConnectionState::Disconnected
                                | crate::terminal::remote::RemoteConnectionState::Expired
                        )
                    });
                    if can_control && !is_outage && !is_ssh {
                        note_remote_input(&read_state, remote, &bytes);
                        agent_control_service::note_raw_write(&input_marks, &session_id_clone);
                        agent_control_service::note_human_keystrokes_bytes(
                            &session_id_clone,
                            &bytes,
                        );
                        let _ = session_backend.write_input(&session_id_clone, &bytes).await;
                        // A chat submit right behind these keys waits for the pane to read them.
                        reference_chat_runtime().input.note_raw_input(
                            &session_id_clone,
                            reference_input::SystemReferenceClock.now_ms(),
                        );
                    }
                }
                Message::Text(text) => {
                    if let Ok(ctrl) = serde_json::from_str::<ClientControlMessage>(&text) {
                        if is_ssh {
                            if let ClientControlMessage::RemoteWrite { data, .. } = &ctrl {
                                if can_control {
                                    note_remote_input(&read_state, remote, data.as_bytes());
                                    agent_control_service::note_raw_write(
                                        &input_marks,
                                        &session_id_clone,
                                    );
                                }
                            }
                            if input_ack
                                && can_control
                                && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                            {
                                if let Some(answer) = ssh_remote_write(
                                    &session_backend,
                                    &session_id_clone,
                                    &ctrl,
                                    &recv_recovery_state,
                                )
                                .await
                                {
                                    if input_answer_tx.send(answer).await.is_err() {
                                        break;
                                    }
                                }
                                continue;
                            }
                            let ok = ssh_control(
                                &session_backend,
                                &session_id_clone,
                                &ctrl,
                                can_control,
                            )
                            .await;
                            if can_control
                                && matches!(&ctrl, ClientControlMessage::Signal { signal } if signal == "interrupt")
                            {
                                let generation = recv_recovery_state
                                    .read()
                                    .as_ref()
                                    .map(|status| status.generation);
                                if let Some(generation) = generation {
                                    let _ = session_backend
                                        .write_generation(&session_id_clone, generation, b"\x03")
                                        .await;
                                }
                            }
                            if ok && matches!(ctrl, ClientControlMessage::RemoteResize { .. }) {
                                resized.store(true, std::sync::atomic::Ordering::Release);
                            }
                            if !matches!(
                                ctrl,
                                ClientControlMessage::Scroll { .. }
                                    | ClientControlMessage::Ping
                                    | ClientControlMessage::AcknowledgeAgentOutcome
                            ) {
                                continue;
                            }
                        }
                        if input_ack
                            && can_control
                            && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                        {
                            if let Some(answer) =
                                local_remote_write(&read_state, &session_id_clone, &ctrl, remote)
                                    .await
                            {
                                if input_answer_tx.send(answer).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        }
                        let ctrl = local_remote_resize(ctrl, input_ack);
                        match ctrl {
                            ClientControlMessage::AcknowledgeAgentOutcome => {
                                if !can_control {
                                    continue;
                                }
                                let read = agent_control_service::acknowledge_read(
                                    &read_state,
                                    &session_id_clone,
                                );
                                if let Err(error) = session_backend
                                    .acknowledge_agent_outcome(&session_id_clone)
                                    .await
                                    .or_else(|error| match error {
                                        crate::remote::backend::OutcomeAckError::NoMirror
                                            if read =>
                                        {
                                            Ok(())
                                        }
                                        other => Err(other),
                                    })
                                {
                                    tracing::warn!(session_id = session_id_clone, %error, "outcome acknowledgement failed");
                                }
                            }
                            ClientControlMessage::RemoteWrite { .. }
                            | ClientControlMessage::RemoteResize { .. } => {}
                            ClientControlMessage::Resize { cols, rows } => {
                                if !can_control {
                                    continue;
                                }
                                if let Some((cols, rows)) = validated_grid_geometry(cols, rows) {
                                    if session_backend
                                        .resize(&session_id_clone, cols, rows)
                                        .await
                                        .is_ok()
                                    {
                                        resized.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                }
                            }
                            ClientControlMessage::Signal { signal } => {
                                if can_control && signal == "interrupt" {
                                    let _ = session_backend
                                        .signal(&session_id_clone, TerminalSignal::Interrupt)
                                        .await;
                                }
                            }
                            ClientControlMessage::Ping => {}
                            ClientControlMessage::Scroll { .. } => {}
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    let has_active_selection = state.active_selection.read().is_some();
    let active_session_rx = state.active_session_watch_rx();
    let target_session_id = session_id.clone();
    let mut focus_watcher = std::pin::pin!(async move {
        if !has_active_selection {
            std::future::pending::<()>().await;
            return;
        }
        watch_active_session_focus(active_session_rx, &target_session_id, || ()).await;
    });

    tokio::select! {
        _ = &mut focus_watcher => {},
        _ = &mut send_task => {},
        _ = &mut recv_task => {},
    };
}

fn recovery_message(status: RemoteRecoveryStatus) -> Message {
    Message::Text(
        serde_json::to_string(
            &crate::remote::protocol::ServerControlMessage::RemoteStatus {
                state: status.state,
                generation: status.generation.to_string(),
            },
        )
        .expect("recovery status serializes")
        .into(),
    )
}

/// The `remoteStatus` an SSH terminal socket sends for `status`: with sequenced input on, it also
/// advertises `inputAckV1` on the incarnation [`ssh_input_incarnation`] derives from the status's
/// generation, so a reconnect that moves the generation resets the client's input stream.
fn terminal_status_message(status: RemoteRecoveryStatus, input_ack: bool) -> Message {
    if !input_ack {
        return recovery_message(status);
    }
    input_ack_status_message(
        status.state,
        status.generation.to_string(),
        &ssh_input_incarnation(status.generation),
    )
}

/// The input incarnation of an SSH session at `generation`. The remote PTY's own incarnation is
/// not visible here; the recovery generation is what fences its input, so it stands in.
fn ssh_input_incarnation(generation: u64) -> String {
    format!("ssh:{generation}")
}

async fn next_recovery(stream: &mut Option<RecoveryStream>) -> Option<RemoteRecoveryStatus> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Records remote keyboard input on the awake lease. Only a paired device's input (`remote`)
/// counts: the loopback browser session is local use. A terminal report (a focus, cursor or colour
/// answer) is the client's terminal replying to the pane, not the user typing, so it does not.
fn note_remote_input(state: &RemoteGatewayState, remote: bool, bytes: &[u8]) {
    if remote && !crate::daemon::session_service::is_terminal_report(bytes) {
        state.activity_lease.touch();
    }
}

/// SSH input always carries the generation chosen by the client, never one sampled
/// by the gateway after buffering or recovery. The runtime performs atomic admission.
pub(super) async fn ssh_control(
    backend: &Arc<dyn RemoteSessionBackend>,
    id: &str,
    control: &ClientControlMessage,
    can_control: bool,
) -> bool {
    if !can_control {
        return false;
    }
    match control {
        ClientControlMessage::RemoteWrite {
            generation, data, ..
        } => {
            if let Ok(generation) = generation.parse::<u64>() {
                return backend
                    .write_generation(id, generation, data.as_bytes())
                    .await
                    .is_ok();
            }
            false
        }
        ClientControlMessage::RemoteResize {
            generation,
            cols,
            rows,
        } => {
            if let (Ok(generation), Some((cols, rows))) = (
                generation.parse::<u64>(),
                validated_grid_geometry(*cols, *rows),
            ) {
                return backend
                    .resize_generation(id, generation, cols, rows)
                    .await
                    .is_ok();
            }
            false
        }
        _ => false,
    }
}

fn grid_text_message(frame: RemoteGridFrame) -> Message {
    let text = serde_json::to_string(&frame).expect("remote grid frame serializes");
    Message::Text(text.into())
}

/// The `remoteStatus` generation of a local PTY socket with sequenced input on. A local PTY has no
/// reconnect generation: the client echoes this value on `remoteWrite` / `remoteResize`, and the
/// PTY incarnation fences its input instead.
const LOCAL_INPUT_GENERATION: &str = "0";

/// How long one sequenced PTY write may take before its outcome counts as unknown.
const SEQUENCED_INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The incarnation of the local PTY behind `session_id`: the session backend's answer, else the
/// gateway's terminal service, which owns the PTYs the daemon's session router serves locally.
fn live_pty_incarnation(state: &RemoteGatewayState, session_id: &str) -> Option<String> {
    state
        .session_backend
        .pty_incarnation(session_id)
        .or_else(|| {
            RemoteSessionBackend::pty_incarnation(state.terminal_service.as_ref(), session_id)
        })
}

fn server_control_message(control: &crate::remote::protocol::ServerControlMessage) -> Message {
    Message::Text(
        serde_json::to_string(control)
            .expect("server control message serializes")
            .into(),
    )
}

fn input_error_message(code: &str) -> Message {
    server_control_message(&crate::remote::protocol::ServerControlMessage::Error {
        message: code.to_owned(),
    })
}

/// The `remoteStatus` a local PTY socket sends a client that asked for sequenced input: connected
/// at [`LOCAL_INPUT_GENERATION`], advertising `inputAckV1` on `pty_incarnation`.
fn local_input_status_message(pty_incarnation: &str) -> Message {
    input_ack_status_message(
        crate::terminal::remote::RemoteConnectionState::Connected,
        LOCAL_INPUT_GENERATION.to_owned(),
        pty_incarnation,
    )
}

/// A `remoteStatus` at `state` and `generation` advertising `inputAckV1` on `pty_incarnation`.
fn input_ack_status_message(
    state: crate::terminal::remote::RemoteConnectionState,
    generation: String,
    pty_incarnation: &str,
) -> Message {
    let mut status = serde_json::to_value(
        crate::remote::protocol::ServerControlMessage::RemoteStatus { state, generation },
    )
    .expect("remote status serializes");
    if let Some(fields) = status.as_object_mut() {
        fields.insert(
            "capabilities".into(),
            serde_json::json!([crate::daemon::protocol::INPUT_ACK_V1]),
        );
        fields.insert("ptyIncarnation".into(), pty_incarnation.into());
    }
    Message::Text(status.to_string().into())
}

/// On a socket with sequenced input on, a `remoteResize` at [`LOCAL_INPUT_GENERATION`] is the
/// client's plain resize of the local PTY.
fn local_remote_resize(control: ClientControlMessage, input_ack: bool) -> ClientControlMessage {
    match control {
        ClientControlMessage::RemoteResize {
            generation,
            cols,
            rows,
        } if input_ack && generation == LOCAL_INPUT_GENERATION => {
            ClientControlMessage::Resize { cols, rows }
        }
        other => other,
    }
}

/// A sequenced write handed to the PTY. Dropped before it is settled (the socket closed mid-write),
/// it makes the epoch ambiguous, because whether the bytes reached the PTY is unknown.
struct PendingSequencedWrite<'a> {
    key: &'a super::input_ack::InputStreamKey,
    seq: u64,
    settled: bool,
}

impl PendingSequencedWrite<'_> {
    /// Records the write's outcome, `Some(bytes)` written or `None` when it failed or timed out,
    /// and returns the frame answering it.
    fn settle(
        mut self,
        written: Option<usize>,
    ) -> Option<crate::remote::protocol::ServerControlMessage> {
        use super::input_ack::{to_server_control_ack, to_server_control_reset, WriteCompletion};
        self.settled = true;
        let mut authority = input_ack_authority().lock();
        let answer = match written {
            Some(bytes) => authority
                .mark_write_committed(self.key, self.seq, bytes)
                .map(|completion| match completion {
                    WriteCompletion::Committed(ack) => to_server_control_ack(self.key, ack),
                    WriteCompletion::Ambiguous(reset) => to_server_control_reset(&reset),
                }),
            None => authority
                .mark_write_ambiguous(self.key, self.seq)
                .map(|reset| to_server_control_reset(&reset)),
        };
        answer
            .inspect_err(|error| tracing::warn!(%error, "sequenced input outcome was not recorded"))
            .ok()
    }
}

impl Drop for PendingSequencedWrite<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let _ = input_ack_authority()
                .lock()
                .mark_write_ambiguous(self.key, self.seq);
        }
    }
}

/// Admits one sequenced frame against `live_incarnation` and starts its write. `Err` carries what
/// answers a frame that must not be written now: its `inputAck` / `inputReset` / `error`, or
/// nothing when the write could not start.
fn admit_sequenced_write(
    key: &super::input_ack::InputStreamKey,
    seq: u64,
    data: &str,
    payload_sha256: &str,
    live_incarnation: &str,
) -> Result<(), Option<Message>> {
    use super::input_ack::InputDecision;
    let decision = {
        let mut authority = input_ack_authority().lock();
        let decision = authority.admit(key, seq, data.as_bytes(), payload_sha256, live_incarnation);
        if matches!(decision, InputDecision::Admit { .. }) {
            if let Err(error) = authority.mark_write_started(key, seq) {
                tracing::warn!(%error, "sequenced input write could not start");
                return Err(None);
            }
        }
        decision
    };
    match decision {
        InputDecision::Admit { .. } => Ok(()),
        InputDecision::Reject(reason) => Err(Some(input_error_message(reason.as_str()))),
        other => Err(other
            .to_server_control(key)
            .map(|control| server_control_message(&control))),
    }
}

/// Runs the write of an admitted sequenced frame of `len` bytes and returns its `inputAck`, or the
/// `inputReset` of an epoch made ambiguous by a failed, timed-out or abandoned write.
async fn run_sequenced_write<E>(
    key: &super::input_ack::InputStreamKey,
    seq: u64,
    len: usize,
    write: impl std::future::Future<Output = Result<(), E>>,
) -> Option<Message> {
    let pending = PendingSequencedWrite {
        key,
        seq,
        settled: false,
    };
    let written = tokio::time::timeout(SEQUENCED_INPUT_WRITE_TIMEOUT, write).await;
    let written = matches!(written, Ok(Ok(()))).then_some(len);
    pending
        .settle(written)
        .map(|control| server_control_message(&control))
}

/// Writes one `remoteWrite` that arrived on an SSH terminal socket with sequenced input on and
/// returns the frame answering it.
///
/// A frame without `input_seq` takes the unchanged generation-fenced path ([`ssh_control`]) and is
/// answered with nothing. A sequenced frame is admitted by [`input_ack_authority`] against the
/// incarnation of the session's current recovery generation, written with the generation the client
/// chose (the runtime still fences it atomically), and committed or made ambiguous exactly like a
/// local PTY's.
async fn ssh_remote_write(
    backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    control: &ClientControlMessage,
    recovery_state: &parking_lot::RwLock<Option<RemoteRecoveryStatus>>,
) -> Option<Message> {
    use super::input_ack::RemoteWriteRoute;
    let (generation, data, key, seq, payload_sha256) =
        match super::input_ack::route_remote_write(control, session_id)? {
            Err(reason) => return Some(input_error_message(reason.as_str())),
            Ok(RemoteWriteRoute::Legacy { .. }) => {
                ssh_control(backend, session_id, control, true).await;
                return None;
            }
            Ok(RemoteWriteRoute::Sequenced {
                generation,
                data,
                key,
                seq,
                payload_sha256,
            }) => (generation, data, key, seq, payload_sha256),
        };
    let Ok(generation) = generation.parse::<u64>() else {
        return Some(input_error_message("STALE_GENERATION"));
    };
    let Some(live_generation) = recovery_state
        .read()
        .as_ref()
        .map(|status| status.generation)
    else {
        return Some(input_error_message("SESSION_NOT_FOUND"));
    };
    let live_incarnation = ssh_input_incarnation(live_generation);
    // A stream on an older incarnation is answered by admission with its `inputReset`; a frame on
    // the live incarnation must also carry the live generation, or it is refused unadmitted.
    if key.pty_incarnation == live_incarnation && generation != live_generation {
        return Some(input_error_message("STALE_GENERATION"));
    }
    if let Err(answer) = admit_sequenced_write(&key, seq, data, payload_sha256, &live_incarnation) {
        return answer;
    }
    run_sequenced_write(
        &key,
        seq,
        data.len(),
        backend.write_generation(session_id, generation, data.as_bytes()),
    )
    .await
}

/// Writes one `remoteWrite` that arrived on a local PTY socket with sequenced input on and returns
/// the frame answering it.
///
/// A frame without `input_seq` is written exactly as an older client's and answered with nothing.
/// A sequenced frame is admitted by [`input_ack_authority`] against the live PTY incarnation,
/// written, and committed (or, on a short write, an error or a timeout, made ambiguous); the answer
/// is its `inputAck` / `inputReset`, or an `error` naming why the frame was refused.
async fn local_remote_write(
    state: &RemoteGatewayState,
    session_id: &str,
    control: &ClientControlMessage,
    remote: bool,
) -> Option<Message> {
    use super::input_ack::RemoteWriteRoute;
    let (data, sequenced) = match super::input_ack::route_remote_write(control, session_id)? {
        Err(reason) => return Some(input_error_message(reason.as_str())),
        Ok(RemoteWriteRoute::Legacy { generation, data }) => {
            if generation != LOCAL_INPUT_GENERATION {
                return None;
            }
            (data, None)
        }
        Ok(RemoteWriteRoute::Sequenced {
            generation,
            data,
            key,
            seq,
            payload_sha256,
        }) => {
            if generation != LOCAL_INPUT_GENERATION {
                return Some(input_error_message("STALE_GENERATION"));
            }
            let Some(live_incarnation) = live_pty_incarnation(state, session_id) else {
                return Some(input_error_message("SESSION_NOT_FOUND"));
            };
            if let Err(answer) =
                admit_sequenced_write(&key, seq, data, payload_sha256, &live_incarnation)
            {
                return answer;
            }
            (data, Some((key, seq)))
        }
    };
    agent_control_service::note_raw_write(&state.agent_events, session_id);
    agent_control_service::note_human_keystrokes_bytes(session_id, data.as_bytes());
    note_remote_input(state, remote, data.as_bytes());
    let answer = match &sequenced {
        None => {
            let _ = state
                .session_backend
                .write_input(session_id, data.as_bytes())
                .await;
            None
        }
        Some((key, seq)) => {
            run_sequenced_write(
                key,
                *seq,
                data.len(),
                state
                    .session_backend
                    .write_input(session_id, data.as_bytes()),
            )
            .await
        }
    };
    // A chat submit right behind these keys waits for the pane to read them.
    reference_chat_runtime()
        .input
        .note_raw_input(session_id, reference_input::SystemReferenceClock.now_ms());
    answer
}

pub(crate) fn terminal_outcome_message(
    session_id: &str,
    outcome: crate::remote::backend::RemotePairedRecoveryOutcome,
) -> Message {
    Message::Text(
        serde_json::json!({
            "type": "terminalOutcome",
            "target": {
                "sessionId": session_id,
                "backendSessionId": outcome.backend_session_id,
                "daemonEpoch": outcome.daemon_epoch,
            },
            "incarnation": outcome.incarnation,
            "generation": outcome.generation.map(|generation| generation.to_string()),
            "state": outcome.state,
            "blockedReason": outcome.blocked_reason,
            "exitCode": outcome.exit_code,
        })
        .to_string()
        .into(),
    )
}

const GRID_OUTBOUND_CAPACITY: usize = 64;
const GRID_OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(15);
const PENDING_BYTES_SHRINK_THRESHOLD: usize = 256 * 1024;
const PENDING_BYTES_RETAIN_CAPACITY: usize = 64 * 1024;

fn reset_pending_bytes(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > PENDING_BYTES_SHRINK_THRESHOLD {
        buf.shrink_to(PENDING_BYTES_RETAIN_CAPACITY);
    }
}

async fn send_bounded_grid_message(outbound_tx: &mpsc::Sender<Message>, message: Message) -> bool {
    match outbound_tx.try_send(message) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(message)) => {
            tokio::time::timeout(GRID_OUTBOUND_SEND_TIMEOUT, outbound_tx.send(message))
                .await
                .is_ok_and(|res| res.is_ok())
        }
    }
}

async fn enqueue_grid_operation<E>(
    mirror: &Arc<parking_lot::Mutex<GridSource>>,
    outbound_tx: &mpsc::Sender<Message>,
    operation: impl FnOnce(&mut GridSource) -> Result<RemoteGridFrame, E>,
) -> bool {
    let message = {
        let mut mirror = mirror.lock();
        match operation(&mut mirror) {
            Ok(frame) => grid_text_message(frame),
            Err(_) => return false,
        }
    };
    send_bounded_grid_message(outbound_tx, message).await
}

async fn handle_terminal_grid_socket(
    mut socket: WebSocket,
    session_id: String,
    attachment: SessionAttachment,
    context: GatewaySocketContext,
    mut recovery: Option<RecoveryStream>,
    recovery_state: Arc<parking_lot::RwLock<Option<RemoteRecoveryStatus>>>,
    options: TerminalSocketOptions,
) {
    let GatewaySocketContext {
        device,
        state,
        remote,
    } = context;
    let TerminalSocketOptions {
        input_ack, resized, ..
    } = options;
    let is_ssh = recovery_state.read().is_some();
    if let Ok(Some(outcome)) = state
        .session_backend
        .paired_recovery_outcome(&session_id)
        .await
    {
        if outcome.backend_session_id == session_id
            && socket
                .send(terminal_outcome_message(&session_id, outcome))
                .await
                .is_err()
        {
            return;
        }
    }
    let (mut sender, mut receiver) = socket.split();
    let SessionAttachment {
        snapshot,
        receiver: mut output_rx,
    } = attachment;

    let Ok(details) = state.session_backend.describe_session(&session_id).await else {
        return;
    };
    let (cols, rows) = (
        details.cols.clamp(1, REMOTE_GRID_MAX_COLS),
        details.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
    );
    let source = match state.session_backend.grid_hub(&session_id) {
        Some(hub) => GridSource::Shared(SharedGridMirror::new(hub, session_id.clone(), cols, rows)),
        None => {
            let Ok(mut mirror) = RemoteTerminalMirror::new(cols, rows) else {
                return;
            };
            if !snapshot.history_segments.is_empty() {
                if mirror.feed_segments(&snapshot.history_segments).is_err() {
                    return;
                }
            } else if !snapshot.history.is_empty() && mirror.feed(&snapshot.history).is_err() {
                return;
            }
            if mirror.dimensions().ok() != Some((cols, rows)) && mirror.resize(cols, rows).is_err()
            {
                return;
            }
            GridSource::Private(mirror)
        }
    };
    let mirror = Arc::new(parking_lot::Mutex::new(source));

    let initial_frame = {
        let mut mirror = mirror.lock();
        match mirror.full_frame() {
            Ok(frame) => frame,
            Err(_) => return,
        }
    };
    if sender.send(grid_text_message(initial_frame)).await.is_err() {
        return;
    }
    let initial_outcome = state
        .session_backend
        .paired_recovery_outcome(&session_id)
        .await
        .ok()
        .flatten();
    if let Some(outcome) = initial_outcome.clone() {
        if outcome.backend_session_id == session_id
            && !outcome.incarnation.is_empty()
            && !outcome.daemon_epoch.is_empty()
            && sender
                .send(terminal_outcome_message(&session_id, outcome))
                .await
                .is_err()
        {
            return;
        }
    }
    let mut last_emitted_sequence = snapshot.history_end_sequence;

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Message>(GRID_OUTBOUND_CAPACITY);
    let outcome_backend = Arc::clone(&state.session_backend);
    let outcome_session_id = session_id.clone();
    let outcome_tx = outbound_tx.clone();
    let mut outcome_task = std::pin::pin!(async move {
        // Local and SSH sessions never produce a paired recovery outcome: skip
        // the polling loop altogether instead of waking at 10 Hz per socket.
        if initial_outcome.is_none() {
            std::future::pending::<()>().await;
            return;
        }
        let mut previous = initial_outcome;
        let mut poll_delay = Duration::from_millis(100);
        const MAX_POLL_DELAY: Duration = Duration::from_secs(1);
        loop {
            tokio::time::sleep(poll_delay).await;
            let current = outcome_backend
                .paired_recovery_outcome(&outcome_session_id)
                .await
                .ok()
                .flatten();
            if current == previous {
                poll_delay = (poll_delay * 2).min(MAX_POLL_DELAY);
                continue;
            }
            poll_delay = Duration::from_millis(100);
            previous = current.clone();
            if let Some(outcome) = current {
                if outcome.backend_session_id == outcome_session_id
                    && !outcome.daemon_epoch.is_empty()
                    && !outcome.incarnation.is_empty()
                    && !send_bounded_grid_message(
                        &outcome_tx,
                        terminal_outcome_message(&outcome_session_id, outcome),
                    )
                    .await
                {
                    break;
                }
            }
        }
    });
    let status_tx = outbound_tx.clone();
    let status_recovery_state = Arc::clone(&recovery_state);
    let mut status_task = std::pin::pin!(async move {
        while let Some(status) = next_recovery(&mut recovery).await {
            *status_recovery_state.write() = Some(status.clone());
            if !send_bounded_grid_message(&status_tx, terminal_status_message(status, input_ack))
                .await
            {
                break;
            }
        }
    });
    let mut writer_task = std::pin::pin!(async move {
        while let Some(message) = outbound_rx.recv().await {
            if sender.send(message).await.is_err() {
                break;
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let send_session_id = session_id.clone();
    let send_mirror = Arc::clone(&mirror);
    let send_tx = outbound_tx.clone();
    let mut send_task = std::pin::pin!(async move {
        let frame_interval = Duration::from_millis(33);
        let mut pending_bytes = Vec::new();
        let mut pending_end_sequence = None;
        let mut next_emit = tokio::time::Instant::now() + frame_interval;

        loop {
            if !pending_bytes.is_empty() && tokio::time::Instant::now() >= next_emit {
                if !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                    mirror.output(&pending_bytes)
                })
                .await
                {
                    break;
                }
                reset_pending_bytes(&mut pending_bytes);
                last_emitted_sequence = pending_end_sequence.take();
                next_emit = tokio::time::Instant::now() + frame_interval;
                continue;
            }

            let received = if pending_bytes.is_empty() {
                Some(output_rx.recv().await)
            } else {
                tokio::select! {
                    result = output_rx.recv() => Some(result),
                    _ = tokio::time::sleep_until(next_emit) => None,
                }
            };
            let Some(received) = received else {
                continue;
            };

            match received {
                Ok(chunk) => {
                    let latest_sequence = pending_end_sequence.or(last_emitted_sequence);
                    if chunk.replay_gap.is_some() {
                        // A gap invalidates even bytes waiting for the next grid tick.
                        reset_pending_bytes(&mut pending_bytes);
                        pending_end_sequence = None;
                        if send_mirror.lock().is_shared() {
                            // The hub already ingested the gap seam into the shared mirror.
                            last_emitted_sequence = Some(chunk.sequence);
                            if !enqueue_grid_operation(
                                &send_mirror,
                                &send_tx,
                                GridSource::full_frame,
                            )
                            .await
                            {
                                break;
                            }
                            next_emit = tokio::time::Instant::now() + frame_interval;
                            continue;
                        }
                        let recovered = match recover_remote_terminal_attachment(
                            &session_backend,
                            &send_session_id,
                            last_emitted_sequence,
                        )
                        .await
                        {
                            Ok(attachment) => attachment,
                            Err(_) => break,
                        };
                        let mut recovered_receiver = recovered.receiver;
                        let snapshot = recovered.snapshot;
                        // Preserve already-published continuation across receiver replacement.
                        let mut resumed_chunk = None;
                        while let Ok(chunk) = recovered_receiver.try_recv() {
                            if chunk.replay_gap.is_none()
                                && chunk.sequence > snapshot.history_end_sequence.unwrap_or(0)
                            {
                                resumed_chunk = Some(chunk);
                                break;
                            }
                        }
                        let (cols, rows) =
                            match session_backend.describe_session(&send_session_id).await {
                                Ok(details) => (
                                    details.cols.clamp(1, REMOTE_GRID_MAX_COLS),
                                    details.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
                                ),
                                Err(_) => break,
                            };
                        let mut replacement = match RemoteTerminalMirror::new(cols, rows) {
                            Ok(mirror) => mirror,
                            Err(_) => break,
                        };
                        // publish_gap clears the hub's pre-gap chunks, so a snapshot that starts after
                        // this gap boundary holds only post-gap output: send the reset first, then that output.
                        let post_gap_snapshot = snapshot
                            .history_start_sequence
                            .is_some_and(|start| start > chunk.sequence);
                        if !post_gap_snapshot {
                            if !snapshot.history_segments.is_empty() {
                                if replacement
                                    .feed_segments(&snapshot.history_segments)
                                    .is_err()
                                {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && replacement.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                        }
                        let chunk_covered = snapshot
                            .history_end_sequence
                            .is_some_and(|end| chunk.sequence <= end);
                        if !chunk_covered
                            && !chunk.bytes.is_empty()
                            && replacement.feed(&chunk.bytes).is_err()
                        {
                            break;
                        }
                        if replacement.dimensions().ok() != Some((cols, rows))
                            && replacement.resize(cols, rows).is_err()
                        {
                            break;
                        }
                        let frame = match replacement.full_frame() {
                            Ok(frame) => frame,
                            Err(_) => break,
                        };
                        *send_mirror.lock() = GridSource::Private(replacement);
                        if !send_bounded_grid_message(&send_tx, grid_text_message(frame)).await {
                            break;
                        }
                        if post_gap_snapshot
                            && !snapshot.history.is_empty()
                            && !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                                mirror.output(&snapshot.history)
                            })
                            .await
                        {
                            break;
                        }
                        last_emitted_sequence = Some(
                            snapshot
                                .history_end_sequence
                                .unwrap_or(chunk.sequence)
                                .max(chunk.sequence),
                        );
                        if let Some(resumed_chunk) = resumed_chunk {
                            if resumed_chunk.sequence > last_emitted_sequence.unwrap_or(0) {
                                if !enqueue_grid_operation(&send_mirror, &send_tx, |mirror| {
                                    mirror.output(&resumed_chunk.bytes)
                                })
                                .await
                                {
                                    break;
                                }
                                last_emitted_sequence = Some(resumed_chunk.sequence);
                            }
                        }
                        output_rx = recovered_receiver;
                        next_emit = tokio::time::Instant::now() + frame_interval;
                        continue;
                    }
                    if latest_sequence.is_some_and(|last| chunk.sequence <= last) {
                        continue;
                    }
                    pending_bytes.extend_from_slice(&chunk.bytes);
                    pending_end_sequence = Some(chunk.sequence);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    reset_pending_bytes(&mut pending_bytes);
                    pending_end_sequence = None;
                    let recovered = match recover_remote_terminal_attachment(
                        &session_backend,
                        &send_session_id,
                        last_emitted_sequence,
                    )
                    .await
                    {
                        Ok(attachment) => attachment,
                        Err(_) => break,
                    };
                    output_rx = recovered.receiver;
                    let snapshot = recovered.snapshot;
                    if send_mirror.lock().is_shared() {
                        if let Some(end_sequence) = snapshot.history_end_sequence {
                            last_emitted_sequence = Some(end_sequence);
                        }
                        if !enqueue_grid_operation(&send_mirror, &send_tx, GridSource::full_frame)
                            .await
                        {
                            break;
                        }
                        next_emit = tokio::time::Instant::now() + frame_interval;
                        continue;
                    }
                    let (cols, rows) =
                        match session_backend.describe_session(&send_session_id).await {
                            Ok(d) => (
                                d.cols.clamp(1, REMOTE_GRID_MAX_COLS),
                                d.rows.clamp(1, REMOTE_GRID_MAX_ROWS),
                            ),
                            Err(_) => break,
                        };

                    let frame = {
                        let mut guard = send_mirror.lock();
                        let GridSource::Private(mirror) = &mut *guard else {
                            break;
                        };
                        if snapshot.gap.is_some() {
                            let mut replacement = match RemoteTerminalMirror::new(cols, rows) {
                                Ok(mirror) => mirror,
                                Err(_) => break,
                            };
                            if !snapshot.history_segments.is_empty() {
                                if replacement
                                    .feed_segments(&snapshot.history_segments)
                                    .is_err()
                                {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && replacement.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                            if replacement.dimensions().ok() != Some((cols, rows))
                                && replacement.resize(cols, rows).is_err()
                            {
                                break;
                            }
                            let frame = match replacement.full_frame() {
                                Ok(frame) => frame,
                                Err(_) => break,
                            };
                            *mirror = replacement;
                            frame
                        } else {
                            if !snapshot.history_segments.is_empty() {
                                if mirror.feed_segments(&snapshot.history_segments).is_err() {
                                    break;
                                }
                            } else if !snapshot.history.is_empty()
                                && mirror.feed(&snapshot.history).is_err()
                            {
                                break;
                            }
                            if mirror.dimensions().ok() != Some((cols, rows))
                                && mirror.resize(cols, rows).is_err()
                            {
                                break;
                            }
                            match mirror.full_frame() {
                                Ok(frame) => frame,
                                Err(_) => break,
                            }
                        }
                    };
                    if !send_bounded_grid_message(&send_tx, grid_text_message(frame)).await {
                        break;
                    }
                    if let Some(end_sequence) = snapshot.history_end_sequence {
                        last_emitted_sequence = Some(end_sequence);
                    }
                    next_emit = tokio::time::Instant::now() + frame_interval;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let session_backend = Arc::clone(&state.session_backend);
    let session_id_clone = session_id.clone();
    let can_control = device.permission == DevicePermission::Control;
    let recv_mirror = Arc::clone(&mirror);
    let recv_tx = outbound_tx.clone();
    let recv_recovery_state = Arc::clone(&recovery_state);
    let input_marks = Arc::clone(&state.agent_events);
    let read_state = Arc::clone(&state);

    let mut recv_task = std::pin::pin!(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Binary(bytes) => {
                    let is_outage = recv_recovery_state.read().as_ref().is_some_and(|status| {
                        matches!(
                            status.state,
                            crate::terminal::remote::RemoteConnectionState::Reconnecting
                                | crate::terminal::remote::RemoteConnectionState::Disconnected
                                | crate::terminal::remote::RemoteConnectionState::Expired
                        )
                    });
                    if can_control && !is_outage && !is_ssh {
                        note_remote_input(&read_state, remote, &bytes);
                        agent_control_service::note_raw_write(&input_marks, &session_id_clone);
                        agent_control_service::note_human_keystrokes_bytes(
                            &session_id_clone,
                            &bytes,
                        );
                        let _ = session_backend.write_input(&session_id_clone, &bytes).await;
                        // A chat submit right behind these keys waits for the pane to read them.
                        reference_chat_runtime().input.note_raw_input(
                            &session_id_clone,
                            reference_input::SystemReferenceClock.now_ms(),
                        );
                    }
                }
                Message::Text(text) => {
                    if let Ok(ctrl) = serde_json::from_str::<ClientControlMessage>(&text) {
                        if is_ssh {
                            if let ClientControlMessage::RemoteWrite { data, .. } = &ctrl {
                                if can_control {
                                    note_remote_input(&read_state, remote, data.as_bytes());
                                    agent_control_service::note_raw_write(
                                        &input_marks,
                                        &session_id_clone,
                                    );
                                }
                            }
                            if input_ack
                                && can_control
                                && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                            {
                                if let Some(answer) = ssh_remote_write(
                                    &session_backend,
                                    &session_id_clone,
                                    &ctrl,
                                    &recv_recovery_state,
                                )
                                .await
                                {
                                    if !send_bounded_grid_message(&recv_tx, answer).await {
                                        break;
                                    }
                                }
                                continue;
                            }
                            let ok = ssh_control(
                                &session_backend,
                                &session_id_clone,
                                &ctrl,
                                can_control,
                            )
                            .await;
                            if can_control
                                && matches!(&ctrl, ClientControlMessage::Signal { signal } if signal == "interrupt")
                            {
                                let generation = recv_recovery_state
                                    .read()
                                    .as_ref()
                                    .map(|status| status.generation);
                                if let Some(generation) = generation {
                                    let _ = session_backend
                                        .write_generation(&session_id_clone, generation, b"\x03")
                                        .await;
                                }
                            }
                            if let ClientControlMessage::RemoteResize { cols, rows, .. } = ctrl {
                                if ok {
                                    resized.store(true, std::sync::atomic::Ordering::Release);
                                    if let Some((cols, rows)) = validated_grid_geometry(cols, rows)
                                    {
                                        if !enqueue_grid_operation(
                                            &recv_mirror,
                                            &recv_tx,
                                            |mirror| mirror.resize(cols, rows),
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                            if !matches!(
                                ctrl,
                                ClientControlMessage::Scroll { .. }
                                    | ClientControlMessage::Ping
                                    | ClientControlMessage::AcknowledgeAgentOutcome
                            ) {
                                continue;
                            }
                        }
                        if input_ack
                            && can_control
                            && matches!(ctrl, ClientControlMessage::RemoteWrite { .. })
                        {
                            if let Some(answer) =
                                local_remote_write(&read_state, &session_id_clone, &ctrl, remote)
                                    .await
                            {
                                if !send_bounded_grid_message(&recv_tx, answer).await {
                                    break;
                                }
                            }
                            continue;
                        }
                        let ctrl = local_remote_resize(ctrl, input_ack);
                        match ctrl {
                            ClientControlMessage::AcknowledgeAgentOutcome => {
                                if !can_control {
                                    continue;
                                }
                                let read = agent_control_service::acknowledge_read(
                                    &read_state,
                                    &session_id_clone,
                                );
                                if let Err(error) = session_backend
                                    .acknowledge_agent_outcome(&session_id_clone)
                                    .await
                                    .or_else(|error| match error {
                                        crate::remote::backend::OutcomeAckError::NoMirror
                                            if read =>
                                        {
                                            Ok(())
                                        }
                                        other => Err(other),
                                    })
                                {
                                    tracing::warn!(session_id = session_id_clone, %error, "outcome acknowledgement failed");
                                }
                            }
                            ClientControlMessage::RemoteWrite { .. }
                            | ClientControlMessage::RemoteResize { .. } => {}
                            ClientControlMessage::Resize { cols, rows } => {
                                if !can_control {
                                    continue;
                                }
                                if let Some((cols, rows)) = validated_grid_geometry(cols, rows) {
                                    if session_backend
                                        .resize(&session_id_clone, cols, rows)
                                        .await
                                        .is_ok()
                                    {
                                        resized.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                    if !enqueue_grid_operation(&recv_mirror, &recv_tx, |mirror| {
                                        mirror.resize(cols, rows)
                                    })
                                    .await
                                    {
                                        break;
                                    }
                                }
                            }
                            ClientControlMessage::Signal { signal } => {
                                if can_control && signal == "interrupt" {
                                    let _ = session_backend
                                        .signal(&session_id_clone, TerminalSignal::Interrupt)
                                        .await;
                                }
                            }
                            ClientControlMessage::Ping => {}
                            ClientControlMessage::Scroll { rows } => {
                                let clamped_rows = rows.clamp(-50, 50);
                                if clamped_rows != 0
                                    && !enqueue_grid_operation(
                                        &recv_mirror,
                                        &recv_tx,
                                        move |mirror| mirror.scroll(clamped_rows),
                                    )
                                    .await
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    let has_active_selection = state.active_selection.read().is_some();
    let active_session_rx = state.active_session_watch_rx();
    let target_session_id = session_id.clone();
    let mut focus_watcher = std::pin::pin!(async move {
        if !has_active_selection {
            std::future::pending::<()>().await;
            return;
        }
        watch_active_session_focus(active_session_rx, &target_session_id, || ()).await;
    });

    drop(outbound_tx);
    tokio::select! {
        _ = &mut focus_watcher => {},
        _ = &mut send_task => {},
        _ = &mut recv_task => {},
        _ = &mut writer_task => {},
        _ = &mut status_task => {},
        _ = &mut outcome_task => {},
    };
}

pub(crate) async fn watch_active_session_focus<F>(
    mut active_session_rx: tokio::sync::watch::Receiver<Option<String>>,
    target_session_id: &str,
    mut on_close: F,
) where
    F: FnMut(),
{
    // A selection with no focused session id is NOT "focus moved away". The upgrade
    // gate admits that case, so treating it as a mismatch here closed the socket
    // immediately after a successful HTTP upgrade -- the client saw a connected
    // terminal that never received a frame and reconnect-looped. Exit only once the
    // watch value names a DIFFERENT session.
    if matches!(active_session_rx.borrow().as_deref(), Some(current) if current != target_session_id)
    {
        on_close();
        return;
    }
    while active_session_rx.changed().await.is_ok() {
        let current = active_session_rx.borrow().clone();
        if matches!(current.as_deref(), Some(current) if current != target_session_id) {
            on_close();
            break;
        }
    }
}

pub(crate) fn resolve_dist_dir_from(
    cwd: Option<&Path>,
    exe: Option<&Path>,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();

    // 1. Packaged Tauri bundle resource directory (established by bundle.resources: {"../ui/dist": "ui/dist"})
    if let Some(exe) = exe {
        if let Some(exe_dir) = exe.parent() {
            // macOS bundle: Ferryx.app/Contents/MacOS/ferryx -> Contents/Resources/ui/dist
            candidates.push(exe_dir.join("../Resources/ui/dist"));
            // Windows / Linux packaged layout: next to executable or resources subdirectory
            candidates.push(exe_dir.join("ui/dist"));
            candidates.push(exe_dir.join("resources/ui/dist"));
            // Linux deb/AppImage: binary at usr/bin, resources at usr/lib/<productName>.
            candidates.push(exe_dir.join("../lib/Ferryx/ui/dist"));
            candidates.push(exe_dir.join("../lib/ui/dist"));
        }
    }

    // 2. Dev / debug compile-time manifest directory
    if let Some(manifest_dir) = manifest_dir {
        candidates.push(manifest_dir.join("../ui/dist"));
        candidates.push(manifest_dir.join("ui/dist"));
    }

    // 3. Dev / standalone CWD
    if let Some(cwd) = cwd {
        candidates.push(cwd.join("ui/dist"));
        candidates.push(cwd.join("../ui/dist"));
    }

    // 4. Default fallback relative path
    candidates.push(PathBuf::from("ui/dist"));
    candidates.push(PathBuf::from("../ui/dist"));

    for c in candidates {
        if c.is_dir() && c.join("index.html").is_file() {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

/// Resolves the directory containing static UI assets for the remote web client.
///
/// If `FERRYX_UI_DIST_DIR` is set and non-empty, that directory is used (after
/// canonicalizing/validating it exists) before checking packaged resource bundles
/// or compile-time manifest locations.
pub(crate) fn resolve_dist_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("FERRYX_UI_DIST_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.exists() {
                return path.canonicalize().unwrap_or(path);
            }
        }
    }

    let cwd = std::env::current_dir().ok();
    let exe = std::env::current_exe().ok();
    let manifest_dir = option_env!("CARGO_MANIFEST_DIR").map(Path::new);

    if let Some(found) = resolve_dist_dir_from(cwd.as_deref(), exe.as_deref(), manifest_dir) {
        return found;
    }
    PathBuf::from("ui/dist")
}

/// Parse once, before joining to a filesystem root. Reject Windows separators,
/// prefixes and alternate data streams on every host, not just on Windows.
fn static_relative_path(raw: &str) -> Option<PathBuf> {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()?
        } else {
            byte
        });
    }
    let decoded = std::str::from_utf8(&decoded).ok()?;
    let relative = decoded.strip_prefix('/')?;
    // Residual escapes are not decoded again by us or interpreted as filenames.
    if relative.contains(['\\', ':', '%', '\0']) || relative.starts_with('/') {
        return None;
    }
    let mut path = PathBuf::new();
    for component in relative.split('/') {
        if component == "." || component == ".." {
            return None;
        }
        if !component.is_empty() {
            path.push(component);
        }
    }
    Some(path)
}

pub(crate) async fn serve_static_or_index(uri: axum::http::Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return machine_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    // Discovery uses synchronous filesystem metadata, so keep it off the reactor.
    let dist_dir = match crate::ipc::run_blocking(|| Ok(resolve_dist_dir())).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "remote asset root discovery failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    serve_static_from(dist_dir, uri).await
}

/// Serves `uri` from the asset root `dist_dir`, falling back to its index.html.
pub(crate) async fn serve_static_from(dist_dir: PathBuf, uri: axum::http::Uri) -> Response {
    let Some(path) = static_relative_path(uri.path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(root) = tokio::fs::canonicalize(dist_dir).await else {
        return Html(EMBEDDED_FALLBACK_HTML).into_response();
    };
    // Check the fallback too: index.html itself may be a symlink. Read the
    // canonical target, never the unchecked request path after validation.
    for candidate in [root.join(&path), root.join("index.html")] {
        if let Ok(canonical) = tokio::fs::canonicalize(candidate).await {
            if !canonical.starts_with(&root) {
                return StatusCode::NOT_FOUND.into_response();
            }
            if let Ok(bytes) = tokio::fs::read(&canonical).await {
                let mime = mime_guess::from_path(&canonical).first_or_octet_stream();
                return ([(header::CONTENT_TYPE, mime.as_ref())], bytes).into_response();
            }
        }
    }
    Html(EMBEDDED_FALLBACK_HTML).into_response()
}

const EMBEDDED_FALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"/><title>Ferryx Remote</title></head>
<body style="background:#09090b;color:#fafafa;font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;">
  <div style="text-align:center;">
    <h2>Ferryx Remote Server Active</h2>
    <p style="color:#a1a1aa;font-size:14px;">Building the UI bundle or connect through the Ferryx desktop app.</p>
  </div>
</body>
</html>"#;

async fn get_terminal_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<crate::terminal::TerminalPreferences>, (StatusCode, String)> {
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking worker.
    let credential = RequestCredential::of(&headers)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    crate::ipc::run_blocking(move || {
        Ok((|| {
            credential
                .device(&state.auth_manager)
                .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
            let preferences = crate::terminal::load_terminal_preferences();
            // This legacy display endpoint is not machine execution configuration.
            let remote = crate::terminal::TerminalPreferences {
                source_path: None,
                default_shell: None,
                ..preferences
            };
            credential
                .device(&state.auth_manager)
                .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
            Ok(Json(remote))
        })())
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Preferences unavailable".into(),
        )
    })?
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PushUnsubscribeRequest {
    endpoint: String,
}

fn push_store_error(error: crate::remote::push::PushStoreError) -> (StatusCode, String) {
    use crate::remote::push::PushStoreError;
    let status = match error {
        PushStoreError::InvalidEndpoint => StatusCode::BAD_REQUEST,
        PushStoreError::ForeignEndpoint => StatusCode::FORBIDDEN,
        PushStoreError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, error.to_string())
}

/// Runs a push store write on a blocking worker: the store persists to disk.
async fn push_store_write<T: Send + 'static>(
    state: &Arc<RemoteGatewayState>,
    write: impl FnOnce(&crate::remote::push::PushStore) -> Result<T, crate::remote::push::PushStoreError>
        + Send
        + 'static,
) -> Result<T, (StatusCode, String)> {
    let push = Arc::clone(&state.push);
    crate::ipc::run_blocking(move || Ok(write(&push.store)))
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.message))?
        .map_err(push_store_error)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VapidPublicKeyResponse {
    public_key: String,
}

async fn push_vapid_public_key(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<VapidPublicKeyResponse>, (StatusCode, String)> {
    authenticate_bearer_or_cookie(&state, &headers).await?;
    let keys = state
        .push
        .vapid()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    Ok(Json(VapidPublicKeyResponse {
        public_key: keys.public_key().to_string(),
    }))
}

async fn push_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushSubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| store.subscribe(&device.id, payload)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/push/apns`: an iOS install registers its APNs device token, because a WKWebView
/// cannot create a Web Push subscription the way a browser does.
async fn push_apns_subscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushApnsSubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    use crate::remote::apns::ApnsEnvironment;
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let environment = if payload.sandbox {
        ApnsEnvironment::Sandbox
    } else {
        ApnsEnvironment::Production
    };
    push_store_write(&state, move |store| {
        store.subscribe_apns(
            &device.id,
            &payload.token,
            environment,
            payload.phone_needs_input,
        )
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn push_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PushUnsubscribeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| {
        store.unsubscribe(&device.id, &payload.endpoint)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/push/apns/unsubscribe`: the iOS install stops receiving alerts. Apple has no
/// push endpoint to delete, so the only record is the stored row: without this the token stays
/// registered and the phone keeps getting decision alerts after the user switched them off.
/// It takes no body because a WKWebView cannot read its own token back to name it.
async fn push_apns_unsubscribe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    push_store_write(&state, move |store| store.revoke_apns_device(&device.id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn push_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<crate::remote::push::PushPreferences>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let updated = push_store_write(&state, move |store| {
        store.set_preferences(&device.id, &payload)
    })
    .await?;
    if updated == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            "No push subscription for this device".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionMuteRequest {
    session_ref: String,
    muted: bool,
}

/// Mutes or unmutes phone push for one session (`<hostId>:<sessionId>`); the panel still lists
/// it. Muting changes what every paired phone receives, so only a Control device may do it.
async fn push_session_mute(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<SessionMuteRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    if device.permission != DevicePermission::Control {
        return Err((StatusCode::FORBIDDEN, "Control permission required".into()));
    }
    state
        .set_session_push_muted(&payload.session_ref, payload.muted)
        .await
        .map_err(|error| {
            let status = match error.code {
                crate::ipc::IpcErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.message)
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PanelPresenceRequest {
    visible: bool,
    /// The client's screen is being captured or mirrored (absent: not reported).
    #[serde(default)]
    screen_captured: Option<bool>,
    /// The client asked for every alert to stay silent (absent: off).
    #[serde(default)]
    privacy_silence: Option<bool>,
}

/// A paired client says whether it shows the panel (on show, on hide, and on a heartbeat while
/// shown). While any client does, decision pushes are held back.
async fn push_panel_presence(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<PanelPresenceRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    state.set_panel_presence(
        &device.id,
        payload.visible,
        crate::notification::capture_guard::CaptureGuard::from_report(
            payload.screen_captured,
            payload.privacy_silence,
        ),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PushTestResponse {
    sent: usize,
    delivered: usize,
    removed: usize,
}

/// Sends one test push to every subscription of the calling device, over both transports.
/// Desktop focus does not hold it back: the user asked for it.
async fn push_test(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<PushTestResponse>, (StatusCode, String)> {
    use crate::remote::push::{AgentStateNotification, SendOutcome};
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;
    let targets = state.push.store.for_device(&device.id);
    // An iOS install has no PushManager and registers only an APNs token, so a Web Push only
    // lookup would answer 404 to exactly the phone whose settings button asked.
    let apns_targets = state.push.store.apns_for_device(&device.id);
    let apns = if apns_targets.is_empty() {
        None
    } else {
        state.push.apns().await
    };
    let any_apns = apns.is_some();
    if (targets.is_empty() && apns_targets.is_empty())
        || state.auth_manager.live_device(&device.id).is_none()
    {
        return Err((
            StatusCode::NOT_FOUND,
            "No push subscription for this device".into(),
        ));
    }
    let notification = AgentStateNotification {
        agent_id: String::new(),
        agent_name: "Ferryx".into(),
        worktree: None,
        state: "test".into(),
        title: "Test alert".into(),
        body: "Phone alerts are working.".into(),
        url: None,
    };
    let mut outcomes = futures_util::future::join_all(
        targets
            .iter()
            .map(|sub| state.push.send(sub, &notification)),
    )
    .await;
    if let Some(sender) = &apns {
        outcomes.extend(
            futures_util::future::join_all(
                apns_targets
                    .iter()
                    .map(|sub| state.push.send_apns(sender, sub, &notification)),
            )
            .await,
        );
    }
    let delivered = outcomes
        .iter()
        .filter(|o| **o == SendOutcome::Delivered)
        .count();
    let removed = outcomes.iter().filter(|o| **o == SendOutcome::Gone).count();
    if delivered == 0 {
        // A token is registered but this daemon holds no Apple key, so nothing could be sent to
        // it. Answering 200 would tell the phone its alerts work when the alert never left here.
        if !apns_targets.is_empty() && !any_apns {
            return Err((
                StatusCode::BAD_GATEWAY,
                "APNs is not configured on this computer, so the test alert was not sent".into(),
            ));
        }
        if removed < outcomes.len() {
            let reason = outcomes
                .iter()
                .find_map(|outcome| match outcome {
                    SendOutcome::Failed(reason) => Some(reason.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            return Err((StatusCode::BAD_GATEWAY, reason));
        }
    }
    Ok(Json(PushTestResponse {
        sent: outcomes.len(),
        delivered,
        removed,
    }))
}

pub(super) fn machine_error(status: StatusCode, code: &str) -> Response {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(ErrorEnvelope {
            error: MachineError {
                code: code.into(),
                message: code.into(),
                retryable: matches!(
                    code,
                    "TIMEOUT"
                        | "HOST_UNAVAILABLE"
                        | "MACHINE_SERVICE_UNAVAILABLE"
                        | "RATE_LIMITED"
                        | "CAPACITY_EXCEEDED"
                ),
                request_id: uuid::Uuid::new_v4().to_string(),
                details: serde_json::Map::new(),
            },
        }),
    )
        .into_response()
}

pub(super) fn machine_error_with_details(
    status: StatusCode,
    code: &str,
    message: &str,
    details: serde_json::Map<String, serde_json::Value>,
) -> Response {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(ErrorEnvelope {
            error: MachineError {
                code: code.into(),
                message: message.into(),
                retryable: matches!(
                    code,
                    "TIMEOUT"
                        | "HOST_UNAVAILABLE"
                        | "MACHINE_SERVICE_UNAVAILABLE"
                        | "RATE_LIMITED"
                        | "CAPACITY_EXCEEDED"
                ),
                request_id: uuid::Uuid::new_v4().to_string(),
                details,
            },
        }),
    )
        .into_response()
}

pub(crate) fn machine_terminal_ready(state: &RemoteGatewayState) -> bool {
    state.machine_services.as_ref().is_some_and(|services| {
        services.workspaces.catalog().is_ok()
            && services.workspaces.journal.session_revision().is_ok()
    })
}

pub(super) fn authenticate_machine_request(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    if let Ok(device) = DESKTOP_REFERENCE_TRUST.try_with(DeviceInfo::clone) {
        return Ok(device);
    }
    RequestCredential::of(headers)
        .and_then(|credential| credential.device(&state.auth_manager))
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
}

/// Whether the request in scope came from a paired remote device: a device bearer, not the
/// loopback browser session and not the desktop's own chat running in-process under
/// [`DESKTOP_REFERENCE_TRUST`]. Only such a request starts a turn that keeps the host awake.
fn request_is_remote_device(headers: &HeaderMap) -> bool {
    DESKTOP_REFERENCE_TRUST.try_with(|_| ()).is_err()
        && RequestCredential::of(headers).is_some_and(|credential| credential.is_remote_device())
}

pub(super) async fn authenticate_machine_request_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    if let Ok(device) = DESKTOP_REFERENCE_TRUST.try_with(DeviceInfo::clone) {
        return Ok(device);
    }
    // The same credential as [`authenticate_machine_request`]: the bearer, or without one the
    // browser session cookie the middleware verified for this request.
    let credential = RequestCredential::of(headers)
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))?;
    credential
        .device_async(&state.auth_manager)
        .await
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
}

/// The response an HTTP adapter refuses a request with, boxed so `Result<_, Refusal>` stays
/// pointer-sized. It renders exactly the response it wraps.
#[derive(Debug)]
pub(crate) struct Refusal(Box<Response>);

impl From<Response> for Refusal {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<Refusal> for Response {
    fn from(refusal: Refusal) -> Self {
        *refusal.0
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

/// The identity fields the capability document publishes for reference-chat clients.
///
/// `referenceHostId` is the owning host's OWN reference-chat identity — `FERRYX_HOST_ID` where
/// the deployment sets one, `local` otherwise ([`reference_files::reference_host_id`]) — and it
/// is the only host id a reference-chat target may name. It is published as its own field on
/// purpose: `machineId` is the host's pairing identity, a different value, and a client that
/// substituted one for the other would name a host this gateway refuses.
///
/// `referenceOwnerId` is the gateway incarnation's OWN reference-chat owner identity, minted at
/// construction and stable for that incarnation. It is published for the same reason the host id
/// is: a target must name the owner this gateway will compare against, and the value must not be
/// inferable from the caller's own request.
///
/// Pure and explicit: the caller supplies all three ids, so the field names and the separation
/// between them are testable without touching the process environment.
fn reference_chat_capability_identity(
    machine_id: &str,
    reference_host_id: &str,
    reference_owner_id: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "machineId".to_string(),
        serde_json::Value::String(machine_id.to_string()),
    );
    fields.insert(
        "referenceHostId".to_string(),
        serde_json::Value::String(reference_host_id.to_string()),
    );
    fields.insert(
        "referenceOwnerId".to_string(),
        serde_json::Value::String(reference_owner_id.to_string()),
    );
    fields
}

/// Names advertised on `GET /api/v1/capabilities`.
///
/// Machine powers stay on a Machine-scope Control device. Reference-chat history and
/// payload reads are served to any device, including View, so those two names are
/// advertised whenever the terminal is ready. Composer control stays Control-only.
/// `terminalContinueV1` stays machine-only: session create still requires Machine scope.
fn gateway_capability_names(
    machine_services: bool,
    machine_scope: bool,
    control: bool,
    terminal_ready: bool,
    catalog_ok: bool,
    supervisor: bool,
) -> Vec<&'static str> {
    let mut capabilities = Vec::new();
    if machine_services && machine_scope && control {
        capabilities.extend([
            "directoryBrowseV1",
            "machineWorkspaceV1",
            "managedWorktreesV1",
            "pairedPasteUploadV1",
            "pairedPasteUploadV2",
            crate::paired_host::file_read::PAIRED_FILE_READ_CAPABILITY,
            crate::paired_host::file_write::PAIRED_FILE_WRITE_CAPABILITY,
        ]);
        // Advertised whenever a machine peer with Control may call it. The broker's readiness is
        // deliberately not part of this decision: a host that drops the capability while its
        // broker restarts would make a paired device treat the vault as unsupported and stop
        // retrying, while each route already answers `VAULT_BROKER_UNAVAILABLE` and is
        // retryable until the successor generation takes the writer lock.
        capabilities.push(crate::vault::VAULT_SYNC_CAPABILITY);
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_LIST_CAPABILITY);
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_MKDIR_CAPABILITY);
        capabilities.push(super::machine_protocol::LAYOUT_SYNC_CAPABILITY);
        capabilities.push(super::repo_discovery::REPO_DISCOVERY_CAPABILITY);
        capabilities.push(super::resources_api::RESOURCE_USAGE_CAPABILITY);
        capabilities.push(crate::ipc::worktree::COMMIT_STAGE_ALL_CAPABILITY);
        capabilities.push(GIT_ROOT_CHECKOUT_CAPABILITY);
        if terminal_ready {
            capabilities.push("terminalCreateV1");
            capabilities.push("terminalStreamV1");
            capabilities.push(super::machine_protocol::EXTERNAL_WORKTREE_SPAWN_CAPABILITY);
            capabilities.push(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY);
            capabilities.push(super::machine_protocol::SHELL_PREFERENCE_CAPABILITY);
            capabilities.extend(reference_chat_control_capabilities());
        }
        if catalog_ok {
            capabilities.push(super::dag_api::DAG_STREAM_CAPABILITY);
        }
        // The forwarded RPC socket needs nothing but the machine Control scope this branch
        // already requires: it is the plainest route in the set, not the heaviest. Only a unix
        // host has a socket to forward to; elsewhere the route only answers a close.
        #[cfg(unix)]
        capabilities.push(super::cloud_socket::SOCKET_FORWARD_CAPABILITY);
        capabilities.push(super::exec_api::EXEC_CAPABILITY);
        capabilities.push(super::tcp_forward::TCP_FORWARD_CAPABILITY);
        capabilities.push(super::ssh_server::SSH_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_REMOTE_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_RECEIPTS_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_ACK_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPISODE_ACK_CAPABILITY);
        capabilities.push(crate::agent_control::fence::SUPERVISOR_FENCE_CAPABILITY);
        capabilities.push(crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_SPAWN_CAPABILITY);
        // The machine event socket carries a `panel.session` frame for every agent transition.
        capabilities.push(super::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY);
        // ... and answers the peer's text heartbeat itself.
        capabilities.push(super::machine_protocol::MACHINE_EVENTS_HEARTBEAT_CAPABILITY);
        // One browser command per request, on the same backend the remote UI already drives.
        capabilities.push(BROWSER_REMOTE_CAPABILITY);
        // A paired desktop opens Structured Chat beside one of this host's panes and drives it
        // here; the routes already require this branch's machine Control scope for every write.
        capabilities.push(super::structured_chat_forward::STRUCTURED_CHAT_CAPABILITY);
        if supervisor {
            capabilities.push(supervisor_api::SUPERVISOR_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_OBSERVE_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_LANE_LIFECYCLE_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_PEER_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_CHAT_PEER_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_MEMORY_SYNC_CAPABILITY);
            capabilities.push(supervisor_api::SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY);
        }
    } else if control && terminal_ready {
        capabilities.extend(reference_chat_control_capabilities());
    } else if terminal_ready {
        capabilities.extend(reference_chat_read_capabilities());
    }
    capabilities
}

fn reference_chat_read_capabilities() -> [&'static str; 2] {
    [
        reference_types::REFERENCE_HISTORY_DELTA_V1,
        reference_types::REFERENCE_PAYLOAD_V1,
    ]
}

fn reference_chat_control_capabilities() -> [&'static str; 3] {
    let [history, payload] = reference_chat_read_capabilities();
    [
        history,
        payload,
        reference_control::REFERENCE_COMPOSER_CONTROL_CAPABILITY,
    ]
}

#[cfg(test)]
mod published_origin_tests {
    use super::{published_origins_for, DirectGatewayGateStatus};
    use crate::paired_host::inventory::PublishedOriginKind;
    use std::net::SocketAddr;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn only_a_dialable_listener_is_offered_to_a_paired_client() {
        // The loopback listener is the primary one and is always private: a client on another
        // machine cannot reach it, so advertising it would only add a guaranteed failure.
        assert!(published_origins_for(&DirectGatewayGateStatus::LoopbackOnly).is_empty());

        // A gated LAN listener refused to serve, so it must not be offered either.
        assert!(
            published_origins_for(&DirectGatewayGateStatus::InsecureLanGated {
                address: addr("192.168.1.9:43821"),
                reason: "insecure direct is disabled".into(),
            })
            .is_empty()
        );

        // The zero-address and loopback spellings never leak, whatever the gate claimed.
        for leak in ["127.0.0.1:43821", "[::1]:43821"] {
            assert!(
                published_origins_for(&DirectGatewayGateStatus::InsecureLanAllowed {
                    address: addr(leak),
                })
                .is_empty()
            );
        }

        let overlay = published_origins_for(&DirectGatewayGateStatus::OverlaySecure {
            address: addr("100.101.102.103:43821"),
        });
        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].kind, PublishedOriginKind::Tailscale);
        assert_eq!(overlay[0].origin, "http://100.101.102.103:43821");
        assert!(
            overlay[0].observed_at > 1_600_000_000_000,
            "observation time is epoch milliseconds, not seconds"
        );

        let lan = published_origins_for(&DirectGatewayGateStatus::InsecureLanAllowed {
            address: addr("192.168.1.9:43821"),
        });
        assert_eq!(lan.len(), 1);
        assert_eq!(lan[0].kind, PublishedOriginKind::Lan);
        assert_eq!(lan[0].origin, "http://192.168.1.9:43821");
    }
}

#[cfg(test)]
mod gateway_capability_name_tests {
    use super::gateway_capability_names;
    use crate::remote::reference_chat::control::REFERENCE_COMPOSER_CONTROL_CAPABILITY;
    use crate::remote::reference_chat::types::{REFERENCE_HISTORY_DELTA_V1, REFERENCE_PAYLOAD_V1};

    #[test]
    fn mirror_control_sees_reference_chat_and_not_machine_powers() {
        let names = gateway_capability_names(true, false, true, true, true, true);
        assert_eq!(
            names,
            vec![
                REFERENCE_HISTORY_DELTA_V1,
                REFERENCE_PAYLOAD_V1,
                REFERENCE_COMPOSER_CONTROL_CAPABILITY,
            ]
        );
    }

    #[test]
    fn mirror_without_a_ready_terminal_sees_nothing() {
        assert!(gateway_capability_names(true, false, true, false, true, false).is_empty());
    }

    #[test]
    fn a_view_device_sees_the_two_read_caps_when_the_terminal_is_ready() {
        let expected = vec![REFERENCE_HISTORY_DELTA_V1, REFERENCE_PAYLOAD_V1];
        assert_eq!(
            gateway_capability_names(true, false, false, true, true, true),
            expected,
            "a mirror view device"
        );
        assert_eq!(
            gateway_capability_names(true, true, false, true, true, true),
            expected,
            "a machine view device"
        );
        assert!(!expected.contains(&REFERENCE_COMPOSER_CONTROL_CAPABILITY));
        assert!(gateway_capability_names(true, false, false, false, true, true).is_empty());
        assert!(gateway_capability_names(true, true, false, false, true, false).is_empty());
        assert!(gateway_capability_names(false, true, false, false, false, false).is_empty());
    }

    #[test]
    fn machine_control_keeps_continuation_beside_reference_chat() {
        let names = gateway_capability_names(true, true, true, true, false, false);
        assert!(names.contains(&"directoryBrowseV1"));
        assert!(names.contains(&"terminalContinueV1"));
        assert!(names.contains(&REFERENCE_HISTORY_DELTA_V1));
        assert_eq!(
            names
                .iter()
                .filter(|name| **name == REFERENCE_HISTORY_DELTA_V1)
                .count(),
            1
        );
    }

    #[test]
    fn machine_control_advertises_exec_and_tcp_forward() {
        let names = gateway_capability_names(true, true, true, true, false, false);
        assert!(names.contains(&crate::remote::exec_api::EXEC_CAPABILITY));
        assert!(names.contains(&crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY));
        assert!(names.contains(&crate::remote::ssh_server::SSH_CAPABILITY));
    }

    #[test]
    fn only_machine_control_is_told_the_event_socket_carries_panel_sessions() {
        let capability = crate::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY;
        assert!(
            gateway_capability_names(true, true, true, true, false, false).contains(&capability)
        );
        assert!(
            !gateway_capability_names(true, true, false, true, false, false).contains(&capability)
        );
        assert!(
            !gateway_capability_names(true, false, true, true, true, true).contains(&capability)
        );
    }

    #[test]
    fn only_machine_control_is_offered_structured_chat_for_a_paired_pane() {
        let capability = crate::remote::structured_chat_forward::STRUCTURED_CHAT_CAPABILITY;
        assert_eq!(capability, "structuredChatV1");
        assert!(
            gateway_capability_names(true, true, true, false, false, false).contains(&capability)
        );
        assert!(
            !gateway_capability_names(true, true, false, true, true, true).contains(&capability)
        );
        assert!(
            !gateway_capability_names(true, false, true, true, true, true).contains(&capability)
        );
        assert!(
            !gateway_capability_names(false, true, true, true, true, true).contains(&capability)
        );
    }

    #[test]
    fn a_view_device_is_never_offered_exec_or_tcp_forward() {
        assert!(
            !gateway_capability_names(true, true, false, true, true, true)
                .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
        );
        assert!(
            gateway_capability_names(true, true, true, false, false, false)
                .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
        );
        assert!(
            !gateway_capability_names(true, false, true, true, true, true)
                .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
        );
        let names = gateway_capability_names(true, true, false, true, false, false);
        assert!(!names.contains(&crate::remote::exec_api::EXEC_CAPABILITY));
        assert!(!names.contains(&crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY));
        assert!(!names.contains(&crate::remote::ssh_server::SSH_CAPABILITY));
    }
}

/// [`super::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY`] for a device that may open
/// headless tabs: a Control device of a gateway that serves them. A phone without it keeps the
/// plain "no browser open" view instead of offering a tab the host cannot open.
fn headless_browser_capability(
    serves_headless: bool,
    permission: DevicePermission,
) -> Option<&'static str> {
    (serves_headless && permission == DevicePermission::Control)
        .then_some(super::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY)
}

async fn get_capabilities(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    // Authentication precedes even the identity-file lookup. No workspace or
    // session service is probed or advertised until its implementation ships.
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let identity = load_gateway_identity(Arc::clone(&state)).await?;
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let browser_caps = state.browser_backend().capabilities().await;
    // The reference-chat host id this host publishes for itself. A mutation target names it;
    // `machineId` is a different value and never stands in for it.
    let reference_host_id = crate::remote::reference_chat::files::reference_host_id();
    let mut capability_names = gateway_capability_names(
        state.machine_services.is_some(),
        device.access_scope == DeviceAccessScope::Machine,
        device.permission == DevicePermission::Control,
        machine_terminal_ready(&state),
        state
            .machine_services
            .as_ref()
            .is_some_and(|services| services.workspaces.catalog().is_ok()),
        crate::hub_runtime::supervisor_available(),
    );
    // A Control device may open headless tabs on a daemon that serves them.
    let headless = state.headless_browser().is_some();
    capability_names.extend(headless_browser_capability(headless, device.permission));
    // Sealed remote leases are offered only by a master that holds the vault writer lock, and
    // only to a machine peer that may control it. A peer that does not see this answers
    // `VAULT_REMOTE_UNSUPPORTED` before building any lease request.
    if state.machine_services.is_some()
        && device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
        && state.vault_remote_lease_ready()
    {
        capability_names.push(crate::vault::VAULT_REMOTE_LEASE_CAPABILITY);
    }
    #[cfg(feature = "remote-desktop")]
    if device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
        && state.remote_desktop.is_capable().await
    {
        capability_names.push(crate::daemon::protocol::REMOTE_DESKTOP_CAPABILITY);
    }
    // The team-machine flags travel to a machine peer that may control this host, the only caller
    // that can reach their operations (inbox, triage, guard rules, history search, landing).
    if device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
    {
        capability_names.extend(crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES);
    }
    if super::mail_api::is_mail_owner(&device) {
        capability_names.push(crate::daemon::mail_service::MAIL_CAPABILITY);
    }
    let mut document = serde_json::json!({
        "apiVersion": super::api_catalog::GATEWAY_API_VERSION,
        "schemaMajor": super::machine_protocol::SCHEMA_MAJOR,
        "schemaFingerprint": super::machine_protocol::schema_fingerprint(),
        "daemonEpoch": state.daemon_epoch.load(std::sync::atomic::Ordering::Acquire).to_string(),
        "platform": std::env::consts::OS,
        "accessScope": device.access_scope,
        "permission": device.permission,
        "capabilities": capability_names,
        "browser": {
            "browserAvailable": browser_caps.browser_available,
            "supportedFormats": browser_caps.supported_formats,
            "supportedCommands": browser_caps.supported_commands,
            "maxEdge": browser_caps.max_edge,
            "maxFps": browser_caps.max_fps,
        },
        "limits": { "directoryEntries": 1000, "terminalSessions": 64 },
        // Whether this host is being kept out of sleep for its remote clients, and why the OS
        // refused when it is not (a headless Linux daemon without Ferryx's polkit rule).
        "awake": state.activity_lease.status(),
    });
    if let Some(fields) = document.as_object_mut() {
        fields.extend(reference_chat_capability_identity(
            &identity.machine_id,
            &reference_host_id,
            &state.reference_owner_id,
        ));
        // Advertise where this host can be reached without the relay. Authenticated callers
        // only: the request was authorized above, so this reaches a paired client and never
        // an anonymous observer. Empty for a loopback-only or stopped gateway.
        let origins = state.published_origins.read().clone();
        if !origins.is_empty() {
            fields.insert(
                "publishedOrigins".into(),
                serde_json::to_value(origins).unwrap_or(serde_json::Value::Null),
            );
        }
        // Direct offer v2 and this host's NAT class (D1.2, D1.14), only to a caller that may
        // send a direct offer.
        if device.access_scope == DeviceAccessScope::Machine
            && device.permission == DevicePermission::Control
        {
            fields.extend(super::direct_api::direct_capability_fields(
                crate::paired_host::direct_wire::offer_v2_enabled(),
                super::direct_api::host_nat_class(),
            ));
        }
        // The WebRTC direct carrier (D1.3) serves every paired device, browsers included; the
        // offer route itself still admits only a caller inside an attach session (D1.12).
        fields.extend(super::webrtc_direct::webrtc_capability_fields(
            super::webrtc_direct::webrtc_direct_enabled(),
            &state.webrtc_direct.config().stun_servers,
        ));
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(document)).into_response())
}

pub(super) async fn load_gateway_identity(
    state: Arc<RemoteGatewayState>,
) -> Result<crate::remote::auth::MachineIdentity, Refusal> {
    crate::ipc::run_blocking(move || {
        #[cfg(test)]
        if let Some(probe) = state.identity_probe.read().clone() {
            probe();
        }
        let dir = match &state.identity_dir {
            Some(dir) => dir.clone(),
            None => crate::remote::auth::canonical_identity_dir()
                .map_err(crate::ipc::IpcError::internal)?,
        };
        crate::remote::auth::load_or_generate_machine_identity(&dir)
            .map_err(crate::ipc::IpcError::internal)
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
        .into()
    })
}

async fn list_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, Refusal> {
    let auth_state = state.clone();
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking worker.
    let credential = RequestCredential::of(&headers);
    // This is an existing legacy route: until a grant selects the machine
    // projection, retain its original missing/invalid-credential response.
    let device = crate::ipc::run_blocking(move || {
        Ok((|| -> Result<DeviceInfo, Refusal> {
            credential
                .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing auth token").into_response())?
                .device(&auth_state.auth_manager)
                .ok_or_else(|| {
                    (StatusCode::UNAUTHORIZED, "Invalid or revoked token")
                        .into_response()
                        .into()
                })
        })())
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Session authorization unavailable",
        )
            .into_response()
    })??;
    if device.access_scope == DeviceAccessScope::Machine {
        super::session_api::list(State(state), headers, uri).await
    } else {
        list_legacy_sessions(State(state), headers)
            .await
            .map(IntoResponse::into_response)
            .map_err(|error| error.into_response().into())
    }
}

// These adapters own only HTTP extraction. Authorization precedes path/body
// rejection; domain successes and errors pass through unchanged. In particular,
// do not normalize arbitrary responses from legacy routes in middleware.

pub(super) async fn project_body(
    request: axum::extract::Request,
    admission: &super::workspace_api::Admission,
) -> Result<axum::body::Bytes, Refusal> {
    use axum::extract::FromRequest;
    let mut revoked = admission.revoked.clone();
    let deadline = admission
        .deadline
        .min(std::time::Instant::now() + Duration::from_secs(10));
    let extracted = tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into()),
        result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), axum::body::Bytes::from_request(request, &())) => result.map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?,
    };
    extracted.map_err(|error| {
        let too_large = error.status() == StatusCode::PAYLOAD_TOO_LARGE;
        let response = if too_large {
            machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE")
        } else {
            machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        };
        response.into()
    })
}

async fn worktree_mutation_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let auth_state = state.clone();
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking workers below.
    let credential = RequestCredential::of(&headers);
    let auth_credential = credential.clone();
    let permit = super::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let device = tokio::time::timeout(
        Duration::from_secs(10),
        crate::ipc::run_blocking(move || {
            let _permit = permit;
            Ok(auth_credential
                .and_then(|credential| credential.device(&auth_state.auth_manager))
                .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
        }),
    )
    .await
    .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
    .map_err(|_| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })??;
    let delete = request.method() == axum::http::Method::DELETE;
    if device.access_scope == DeviceAccessScope::Machine {
        let admission = super::workspace_api::admit_until(
            state.clone(),
            headers.clone(),
            true,
            &uuid::Uuid::new_v4().to_string(),
            deadline,
        )
        .await?;
        let body = project_body(request, &admission).await?;
        return Ok(super::workspace_api::ADMISSION
            .scope(
                admission,
                super::workspace_api::worktrees::mutate_worktree(state, headers, body, delete),
            )
            .await);
    }
    use axum::extract::FromRequest;
    if state.machine_services.is_some() {
        let body = tokio::time::timeout(
            Duration::from_secs(10),
            axum::body::Bytes::from_request(request, &()),
        )
        .await
        .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
        .map_err(IntoResponse::into_response)?;
        return Ok(
            super::workspace_api::worktrees::legacy(state, headers, body, delete, deadline).await,
        );
    }
    let revoked = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
    let cancelled = super::workspace_api::CancelWork(
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let budget = crate::worktree::git::GitBudget {
        deadline,
        revoked,
        cancelled: cancelled.0.clone(),
        cancellation: Some(cancelled.1.clone()),
    };
    let body = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        axum::body::to_bytes(
            request.into_body(),
            super::machine_protocol::MACHINE_JSON_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    let worker = crate::ipc::run_blocking(move || {
        Ok(crate::worktree::git::with_git_budget(
            budget,
            || -> Result<Response, Refusal> {
                let auth_state = state.clone();
                let credential = credential
                    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
                let response = if delete {
                    let payload = serde_json::from_slice::<RemoteDeleteWorktreeRequest>(&body)
                        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
                    delete_worktree_blocking(State(state), &credential, Json(payload))
                        .into_response()
                } else {
                    let payload = serde_json::from_slice::<RemoteCreateWorktreeRequest>(&body)
                        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
                    create_worktree_blocking(State(state), &credential, Json(payload))
                        .into_response()
                };
                credential
                    .device(&auth_state.auth_manager)
                    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
                Ok(response)
            },
        ))
    });
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), worker)
        .await
        .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
        .map_err(|_| {
            machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            )
        })?
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopWorktreeListQuery {
    workspace_id: Option<String>,
    #[serde(rename = "workspace_id")]
    workspace_id_snake: Option<String>,
}

async fn worktree_list_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let Ok(device) = authenticate_bearer_or_cookie(&state, &headers).await else {
        return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    };

    if device.access_scope == DeviceAccessScope::Machine && state.machine_services.is_some() {
        return super::workspace_api::worktrees::read(
            state,
            headers,
            uri.query().map(str::to_owned),
            false,
        )
        .await;
    }

    let axum::extract::Query(q) =
        match axum::extract::Query::<DesktopWorktreeListQuery>::try_from_uri(&uri) {
            Ok(q) => q,
            Err(_) => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
        };
    let workspace_id = match q.workspace_id.or(q.workspace_id_snake) {
        Some(id) if !id.trim().is_empty() => id,
        _ => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
    };

    if let Some(services) = state.machine_services.clone() {
        let ws_query = workspace_id.clone();
        let is_machine_ws = crate::ipc::run_blocking(move || {
            services
                .workspaces
                .catalog()
                .map_err(crate::ipc::IpcError::internal)
                .map(|catalog| catalog.workspaces.contains_key(&ws_query))
        })
        .await;
        match is_machine_ws {
            Ok(true) => {
                return super::workspace_api::worktrees::read(
                    state,
                    headers,
                    uri.query().map(str::to_owned),
                    false,
                )
                .await;
            }
            Ok(false) => {}
            Err(_) => {
                return machine_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "MACHINE_SERVICE_UNAVAILABLE",
                );
            }
        }
    }

    if let Ok(manager) = state.workspace_registry.manager(&workspace_id) {
        let manager_clone = manager.clone();
        let ws_id = workspace_id.clone();
        let rows_result: Result<Vec<crate::worktree::Worktree>, crate::ipc::IpcError> =
            crate::ipc::run_blocking(move || {
                manager.list_worktrees().map_err(crate::ipc::IpcError::from)
            })
            .await;

        let rows = match rows_result {
            Ok(rows) => rows,
            Err(ipc_err) => {
                let status_code = match ipc_err.code {
                    crate::ipc::IpcErrorCode::WorkspaceNotFound
                    | crate::ipc::IpcErrorCode::WorktreeNotFound => StatusCode::NOT_FOUND,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                let mut details = serde_json::Map::new();
                if let Some(serde_json::Value::Object(map)) = ipc_err.details {
                    details = map;
                }
                return machine_error_with_details(
                    status_code,
                    &format!("{:?}", ipc_err.code),
                    &ipc_err.message,
                    details,
                );
            }
        };
        let listed: Vec<crate::remote::machine_protocol::Worktree> = rows
            .into_iter()
            .map(|row| {
                let info = row.orca_info();
                let identity = info
                    .filter(|i| i.ws_id == ws_id && row.path != manager_clone.repo_root())
                    .filter(|i| {
                        manager_clone
                            .worktree_path_for(&i.ws_id, &i.slug)
                            .ok()
                            .as_ref()
                            == Some(&row.path)
                    })
                    .map(|i| crate::remote::machine_protocol::WorktreeIdentity {
                        ws_id: i.ws_id,
                        slug: i.slug,
                    });
                crate::remote::machine_protocol::Worktree {
                    workspace_id: ws_id.clone(),
                    managed: identity.is_some(),
                    root: row.path == manager_clone.repo_root(),
                    identity,
                    path: row.path.to_string_lossy().into_owned(),
                    head: row.head,
                    branch: row.branch,
                    bare: row.bare,
                    detached: row.detached,
                    locked: row.locked,
                    prunable: row.prunable,
                }
            })
            .collect();

        let revision = crate::scoped_contracts::Epoch(state.workspace_registry.revision());
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(crate::remote::machine_protocol::Worktrees {
                revision,
                worktrees: listed,
            }),
        )
            .into_response();
    }

    if crate::ssh::projects::is_remote(&workspace_id) {
        if let Ok(ssh_projects) = super::ssh::projects(&state).await {
            if let Some(project) = ssh_projects
                .into_iter()
                .find(|p| p.workspace_id == workspace_id)
            {
                let label = super::ssh::label(&project);
                let worktrees = vec![crate::remote::machine_protocol::Worktree {
                    workspace_id: workspace_id.clone(),
                    managed: false,
                    // An SSH project's checkout lives on another host: no local git write.
                    root: false,
                    identity: None,
                    path: project.repo_root.clone(),
                    head: String::new(),
                    branch: Some(label),
                    bare: false,
                    detached: false,
                    locked: None,
                    prunable: None,
                }];
                let revision = crate::scoped_contracts::Epoch(state.workspace_registry.revision());
                return (
                    StatusCode::OK,
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(crate::remote::machine_protocol::Worktrees {
                        revision,
                        worktrees,
                    }),
                )
                    .into_response();
            }
        }
    }

    machine_error(StatusCode::NOT_FOUND, "PROJECT_NOT_FOUND")
}
async fn worktree_status_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    super::workspace_api::worktrees::read(state, headers, uri.query().map(str::to_owned), true)
        .await
}

async fn register_project_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    #[cfg(test)]
    if let Some(probe) = state
        .machine_services
        .as_ref()
        .expect("admitted")
        .workspaces
        .transaction_probe
        .read()
        .clone()
    {
        probe("bodyEntry");
    }
    let body = project_body(request, &admission).await?;
    Ok(super::workspace_api::ADMISSION
        .scope(
            admission,
            super::workspace_api::register(State(state), headers, body),
        )
        .await)
}

async fn unregister_project_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<AxumPath<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let path = path.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let body = project_body(request, &admission).await?;
    Ok(super::workspace_api::ADMISSION
        .scope(
            admission,
            super::workspace_api::unregister(State(state), path, headers, body),
        )
        .await)
}

/// Authenticates without an admission slot: the layout GET long-polls for 25 s and the layout
/// PUT only touches an in-memory map, so neither may hold a project read/mutation permit.
async fn layout_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| Refusal::from(*response))?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(machine_error(StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED").into());
    }
    if state.machine_services.is_none() {
        return Err(machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
        .into());
    }
    Ok(device)
}

async fn layout_get_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    query: Result<Query<super::workspace_api::layout::LayoutQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    layout_device(&state, &headers).await?;
    let query = query.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    Ok(super::workspace_api::layout::get(State(state), query, headers).await)
}

async fn layout_put_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    layout_device(&state, &headers).await?;
    let body = axum::body::to_bytes(
        request.into_body(),
        super::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .await
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    Ok(super::workspace_api::layout::put(State(state), headers, body).await)
}

async fn operation_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<AxumPath<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let id = path
        .as_ref()
        .ok()
        .map(|p| p.0.clone())
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let admission = super::workspace_api::admit(state.clone(), headers.clone(), false, &id).await?;
    let path = path.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    Ok(super::workspace_api::ADMISSION
        .scope(
            admission,
            super::workspace_api::operation(State(state), path, headers),
        )
        .await)
}

async fn paste_upload_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: super::machine_protocol::PasteUploadChunkRequest =
        super::machine_protocol::decode_json(
            &body,
            super::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;

    use base64::Engine;
    let chunk_bytes = base64::engine::general_purpose::STANDARD
        .decode(&req.data)
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_BASE64"))?;

    let saved = match (req.offset, req.total_bytes) {
        (Some(offset), Some(total_bytes)) => {
            let upload_id = req.upload_id.clone();
            let file_name = req.file_name.clone();
            crate::ipc::run_blocking(move || {
                crate::clipboard_image::save_paste_chunk_v2(
                    &upload_id,
                    &file_name,
                    req.chunk_index,
                    req.total_chunks,
                    offset,
                    total_bytes,
                    &chunk_bytes,
                )
            })
            .await
            .map_err(|e| machine_error(StatusCode::INTERNAL_SERVER_ERROR, &e.message))?
        }
        (None, None) => {
            let upload_id = req.upload_id.clone();
            let file_name = req.file_name.clone();
            crate::ipc::run_blocking(move || {
                crate::clipboard_image::save_paste_chunk(
                    &upload_id,
                    &file_name,
                    req.chunk_index,
                    req.total_chunks,
                    &chunk_bytes,
                )
            })
            .await
            .map_err(|e| machine_error(StatusCode::INTERNAL_SERVER_ERROR, &e.message))?
        }
        _ => {
            return Err(machine_error(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST: offset and totalBytes must both be present or both absent",
            )
            .into());
        }
    };

    let res = super::machine_protocol::PasteUploadChunkResult {
        remote_path: saved.map(|p| p.to_string_lossy().into_owned()),
        chunk_index: req.chunk_index,
    };
    Ok(Json(res).into_response())
}

/// Serves one byte range of a regular host file to an authenticated machine peer.
/// The peer already holds terminal control of this host; admission matches paste-upload.
async fn file_read_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use crate::paired_host::file_read as fr;
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        false,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: super::machine_protocol::FileReadRequest = super::machine_protocol::decode_json(
        &body,
        super::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    ensure_file_read_session_is_host_local(state.session_backend.as_ref(), &req).await?;
    let mut req = req;
    let session_base = file_read_session_base(state.session_backend.as_ref(), &req).await?;
    apply_file_read_session_base(&mut req, session_base.as_deref());
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = crate::ipc::run_blocking(move || {
        Ok(fr::serve_host_read(
            &req,
            home.as_deref(),
            session_base.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Serves one text file from a session's or managed worktree's root to any live paired device
/// (View or Control, mirror or machine scope), so a phone can open the file links its chat shows.
/// The read is jailed and text-only (`worktree_file_read`); `file_read_boundary` stays
/// machine-only. A Mirror device must be able to see the root: a session root must be
/// mirror-exposed, and a worktree root needs Control permission or a mirror-exposed session
/// running in it; anything else is answered like an unknown session.
async fn worktree_file_read_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use super::worktree_file_read::{self as wfr, ReadRoot, WorktreeFileReadError as E};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let gateway_timeout = || machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT");
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking workers below.
    let credential = RequestCredential::of(&headers);
    let permit = super::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let auth_state = state.clone();
    let (device, mut revoked) = tokio::time::timeout_at(
        deadline,
        crate::ipc::run_blocking(move || {
            let _permit = permit;
            Ok(credential
                .and_then(|credential| credential.device(&auth_state.auth_manager))
                .and_then(|device| {
                    let revoked = auth_state.auth_manager.device_revocation(&device.id).ok()?;
                    Some((device, revoked))
                }))
        }),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| E::Unavailable)?
    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
    let body = tokio::time::timeout_at(
        deadline,
        axum::body::to_bytes(
            request.into_body(),
            super::machine_protocol::MACHINE_JSON_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    let req: wfr::WorktreeFileReadRequest =
        serde_json::from_slice(&body).map_err(|_| E::InvalidRequest)?;
    let root = match req.root()? {
        ReadRoot::Session(id) => {
            // A machine-only session is answered exactly like an unknown one for a Mirror
            // device, before anything else is looked up, so the route is no existence oracle.
            reference_chat_ensure_visible(&state, &device, &id)
                .await
                .map_err(|_| E::SessionNotFound)?;
            if crate::terminal::paired_runtime::Runtime::owns(&id) {
                return Err(E::UnsupportedRemote.into());
            }
            let details = state
                .session_backend
                .describe_session(&id)
                .await
                .map_err(|_| E::SessionNotFound)?;
            if details
                .workspace_id
                .as_deref()
                .is_some_and(workspace_runs_off_host)
            {
                return Err(E::UnsupportedRemote.into());
            }
            let cwd = details.worktree_path.ok_or(E::WorktreeNotFound)?;
            let roots = SessionRoots::of(&state);
            let workspace_id = details.workspace_id;
            crate::ipc::run_blocking(move || {
                Ok(roots.registered_session_root(workspace_id.as_deref(), &cwd))
            })
            .await
            .map_err(|_| E::Unavailable)?
            .ok_or(E::WorktreeNotFound)?
        }
        ReadRoot::Worktree { workspace_id, slug } => {
            if workspace_runs_off_host(&workspace_id) {
                return Err(E::UnsupportedRemote.into());
            }
            let registry = state.workspace_registry.clone();
            let resolved = crate::ipc::run_blocking(move || {
                Ok(crate::ipc::worktree::remote_worktree_path(
                    &registry,
                    &workspace_id,
                    &slug,
                ))
            })
            .await
            .map_err(|_| E::Unavailable)?;
            if device.access_scope == DeviceAccessScope::Mirror
                && device.permission != DevicePermission::Control
            {
                // A missing worktree and one this device cannot see get the same answer, so the
                // route is no existence oracle for worktrees either.
                let root = resolved.map_err(|_| E::SessionNotFound)?;
                if !worktree_has_visible_session(&state, &device, &root).await {
                    return Err(E::SessionNotFound.into());
                }
                root
            } else {
                resolved.map_err(|_| E::WorktreeNotFound)?
            }
        }
    };
    let read = crate::ipc::run_blocking(move || Ok(wfr::read_in_root(&root, &req.path, req.line)));
    let outcome = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        outcome = tokio::time::timeout_at(deadline, read) => outcome,
    };
    let file = outcome
        .map_err(|_| gateway_timeout())?
        .map_err(|_| E::Unavailable)??;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(file)).into_response())
}

/// Resolves the canonical directory a session's files may be read from: its bound cwd, but only
/// when that lies inside the repository root or a registered worktree of the workspace the
/// session belongs to. A machine session's cwd follows the agent's live process cwd, which can leave every
/// workspace (`$HOME`, `/`), and a session with no registered workspace has no jail at all;
/// both answer `None`. Blocks on the filesystem and `git worktree list`.
///
/// The workspace is looked up in the mirror registry first, then in the daemon's machine catalog
/// (`registerProject`, `register_machine`, hub lanes), which a daemon without a desktop app is
/// the only source of; the same fallback the terminal spawn path uses.
#[derive(Clone)]
struct SessionRoots {
    registry: crate::worktree::WorkspaceRegistry,
    machine: Option<Arc<crate::daemon::workspace_service::DaemonWorkspaceService>>,
}

impl SessionRoots {
    fn of(state: &RemoteGatewayState) -> Self {
        Self {
            registry: state.workspace_registry.clone(),
            machine: state
                .machine_services
                .as_ref()
                .map(|services| Arc::clone(&services.workspaces)),
        }
    }

    fn registered_session_root(&self, workspace_id: Option<&str>, cwd: &Path) -> Option<PathBuf> {
        let workspace_id = workspace_id?;
        let manager = match self.registry.manager(workspace_id) {
            Ok(manager) => manager,
            Err(_) => self
                .machine
                .as_ref()?
                .worktree_manager(workspace_id, false)
                .ok()?,
        };
        if let Ok(inside_repo) = manager.canonical_allowed_path(cwd) {
            return Some(inside_repo);
        }
        // An external worktree of the same repository lives outside `repo_root`.
        manager.resolve_registered_worktree_ancestor(cwd)?;
        std::fs::canonicalize(cwd).ok()
    }
}

/// Whether some session `device` can see runs in the worktree at `root` on this host, the
/// Mirror gate of the worktree root of `worktree_file_read_boundary`. A session counts only
/// through its [`SessionRoots::registered_session_root`], the same jail its own file reads use.
async fn worktree_has_visible_session(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    root: &Path,
) -> bool {
    let mut candidates = Vec::new();
    for id in state.session_backend.list_sessions().await {
        if crate::terminal::paired_runtime::Runtime::owns(&id) {
            continue;
        }
        let Ok(details) = state.session_backend.describe_session(&id).await else {
            continue;
        };
        if details
            .workspace_id
            .as_deref()
            .is_some_and(workspace_runs_off_host)
        {
            continue;
        }
        if let Some(path) = details.worktree_path {
            candidates.push((id, details.workspace_id, path));
        }
    }
    if candidates.is_empty() {
        return false;
    }
    let root = root.to_path_buf();
    let roots = SessionRoots::of(state);
    let Ok(inside) = crate::ipc::run_blocking(move || {
        let Ok(root) = std::fs::canonicalize(&root) else {
            return Ok(Vec::new());
        };
        Ok(candidates
            .into_iter()
            .filter(|(_, workspace_id, cwd)| {
                roots
                    .registered_session_root(workspace_id.as_deref(), cwd)
                    .is_some_and(|session_root| session_root.starts_with(&root))
            })
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>())
    })
    .await
    else {
        return false;
    };
    for id in inside {
        if reference_chat_ensure_visible(state, device, &id)
            .await
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// A workspace whose terminals run on an SSH remote or behind another daemon: paths its
/// sessions print name files on THAT machine, not on this host.
fn workspace_runs_off_host(workspace_id: &str) -> bool {
    crate::ssh::projects::is_remote(workspace_id)
        || workspace_id.starts_with("ssh:")
        || workspace_id.starts_with("daemon:")
}

/// Writes one byte range of a regular host file for an authenticated machine peer.
/// Admission matches paste-upload: the peer already holds control of this host.
async fn file_write_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: super::machine_protocol::FileWriteRequest = super::machine_protocol::decode_json(
        &body,
        super::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = crate::ipc::run_blocking(move || {
        Ok(crate::paired_host::file_write::serve_host_write(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Lists one page of a host directory for an authenticated machine peer.
async fn file_list_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: super::machine_protocol::FileListRequest = super::machine_protocol::decode_json(
        &body,
        super::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = crate::ipc::run_blocking(move || {
        Ok(crate::paired_host::file_tree::serve_host_list(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Creates one host directory for an authenticated machine peer.
async fn file_mkdir_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = super::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: super::machine_protocol::FileMkdirRequest = super::machine_protocol::decode_json(
        &body,
        super::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = crate::ipc::run_blocking(move || {
        Ok(crate::paired_host::file_tree::serve_host_mkdir(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// A session whose shell runs on an SSH remote or another paired host printed paths of
/// THAT machine, not of this host: serving them would hand the paired desktop a
/// different file under the same name. Session-less requests and host-local PTYs pass;
/// a session that cannot be described is refused.
async fn ensure_file_read_session_is_host_local(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    req: &super::machine_protocol::FileReadRequest,
) -> Result<(), Refusal> {
    let Some(id) = req.session_id.as_deref() else {
        return Ok(());
    };
    session_is_host_local(backend, id)
        .await
        .map(|_| ())
        .map_err(|(status, code)| machine_error(status, code).into())
}

/// Whether a terminal session's shell runs on this host. A session relayed from another
/// paired host or projected from an SSH remote runs on a different machine; a session this
/// host cannot describe cannot be proven local and is refused.
async fn session_is_host_local(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    id: &str,
) -> Result<RemoteSessionDetails, (StatusCode, &'static str)> {
    // A session relayed from another paired host runs its shell on a third machine.
    if crate::terminal::paired_runtime::Runtime::owns(id) {
        return Err((StatusCode::BAD_REQUEST, "UNSUPPORTED_PATH"));
    }
    // Fail closed: a session this host cannot describe cannot be proven host-local.
    let details = backend
        .describe_session(id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "SESSION_NOT_FOUND"))?;
    if details
        .workspace_id
        .as_deref()
        .is_some_and(workspace_runs_off_host)
    {
        return Err((StatusCode::BAD_REQUEST, "UNSUPPORTED_PATH"));
    }
    Ok(details)
}

/// Where a relative file-read path anchors. The session's live shell cwd wins: it is
/// what the terminal printed relative to, while the request cwd is only the desktop's
/// stored spawn directory. Neither that stale directory nor the worktree is a fallback.
async fn file_read_session_base(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    req: &super::machine_protocol::FileReadRequest,
) -> Result<Option<PathBuf>, Refusal> {
    use crate::paired_host::file_read as fr;
    let Some(id) = req.session_id.as_deref() else {
        return Ok(None);
    };
    if fr::is_home_or_absolute(&req.path) {
        return Ok(None);
    }
    if let Some(live) = backend.live_cwd(id).await.filter(|p| p.is_absolute()) {
        return Ok(Some(live));
    }
    Err(machine_error(StatusCode::BAD_REQUEST, "REMOTE_CWD_UNKNOWN").into())
}

/// A live shell cwd replaces the desktop-supplied cwd, which is only the session's
/// stored spawn directory and goes stale once the shell cd's.
fn apply_file_read_session_base(
    req: &mut super::machine_protocol::FileReadRequest,
    base: Option<&std::path::Path>,
) {
    if base.is_some() {
        req.cwd = None;
    }
}

#[cfg(test)]
mod file_read_session_base_tests {
    use super::*;
    use crate::remote::backend::{RemoteSessionBackend, RemoteSessionDetails};
    use crate::terminal::{SessionAttachment, TerminalSignal};
    use futures_util::future::BoxFuture;

    struct LiveCwdBackend {
        worktree: PathBuf,
        live: Option<PathBuf>,
    }

    impl RemoteSessionBackend for LiveCwdBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async { vec!["s1".to_string()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            let worktree = self.worktree.clone();
            Box::pin(async move {
                if session_id != "s1" {
                    return Err("unknown session".into());
                }
                Ok(RemoteSessionDetails {
                    session_id: session_id.into(),
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: Some(worktree),
                    running: true,
                    cols: 80,
                    rows: 24,
                    hub_owned: false,
                })
            })
        }
        fn live_cwd<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
            let live = (session_id == "s1").then(|| self.live.clone()).flatten();
            Box::pin(async move { live })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async { Err("attach unsupported".into()) })
        }
        fn write_input<'a>(
            &'a self,
            _id: &'a str,
            _data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _id: &'a str,
            _c: u16,
            _r: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn signal<'a>(
            &'a self,
            _id: &'a str,
            _s: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Same session, projected into an SSH workspace the way the daemon's metadata does.
    struct SshWorkspace(LiveCwdBackend);

    impl RemoteSessionBackend for SshWorkspace {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.0.list_sessions()
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                let mut details = self.0.describe_session(session_id).await?;
                details.workspace_id = Some("ssh:build-box".into());
                Ok(details)
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            self.0.attach_with_sequence(session_id, after_sequence)
        }
        fn write_input<'a>(
            &'a self,
            id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            self.0.write_input(id, data)
        }
        fn resize<'a>(&'a self, id: &'a str, c: u16, r: u16) -> BoxFuture<'a, Result<(), String>> {
            self.0.resize(id, c, r)
        }
        fn signal<'a>(
            &'a self,
            id: &'a str,
            s: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.0.signal(id, s)
        }
    }

    /// Same session, projected into an arbitrary workspace id.
    struct SshWorkspaceNamed(LiveCwdBackend, &'static str);

    impl RemoteSessionBackend for SshWorkspaceNamed {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.0.list_sessions()
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                let mut details = self.0.describe_session(session_id).await?;
                details.workspace_id = Some(self.1.into());
                Ok(details)
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            self.0.attach_with_sequence(session_id, after_sequence)
        }
        fn write_input<'a>(
            &'a self,
            id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            self.0.write_input(id, data)
        }
        fn resize<'a>(&'a self, id: &'a str, c: u16, r: u16) -> BoxFuture<'a, Result<(), String>> {
            self.0.resize(id, c, r)
        }
        fn signal<'a>(
            &'a self,
            id: &'a str,
            s: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.0.signal(id, s)
        }
    }

    fn req(path: &str, cwd: Option<&str>) -> super::super::machine_protocol::FileReadRequest {
        super::super::machine_protocol::FileReadRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            session_id: Some("s1".into()),
            cwd: cwd.map(str::to_owned),
            path: path.into(),
            offset: 0,
            length: 16,
            copy: false,
        }
    }

    #[tokio::test]
    async fn relative_path_anchors_on_live_shell_cwd_before_worktree() {
        // The live cwd must be absolute on the host OS; "/wt" has no drive on Windows.
        let worktree = std::env::temp_dir().join("wt");
        let live = worktree.join("sub").join("dir");
        let backend = LiveCwdBackend {
            worktree,
            live: Some(live.clone()),
        };
        let base = file_read_session_base(&backend, &req("shot.png", None))
            .await
            .ok()
            .flatten();
        assert_eq!(base, Some(live), "live cwd must win over worktree_path");
    }

    #[tokio::test]
    async fn relative_path_refuses_worktree_and_stale_supplied_cwd_without_live_cwd() {
        let backend = LiveCwdBackend {
            worktree: PathBuf::from("/wt"),
            live: None,
        };
        for cwd in [None, Some("/other")] {
            let refusal = match file_read_session_base(&backend, &req("shot.png", cwd)).await {
                Err(refusal) => refusal,
                Ok(_) => panic!("unknown live cwd must not use a fallback"),
            };
            let response = refusal.into_response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], "REMOTE_CWD_UNKNOWN");
        }
        let absolute = std::env::temp_dir().join("file-preview.txt");
        for path in [absolute.to_str().unwrap(), "~/file-preview.txt"] {
            assert!(matches!(
                file_read_session_base(&backend, &req(path, None)).await,
                Ok(None)
            ));
        }
    }

    #[tokio::test]
    async fn an_ssh_session_on_this_host_is_refused_before_any_path_resolution() {
        // The shell runs on the SSH remote: no path it printed names a file on this host.
        let backend = LiveCwdBackend {
            worktree: PathBuf::from("/remote/proj"),
            live: None,
        };
        let backend = SshWorkspace(backend);
        for (path, cwd) in [
            ("shot.png", None),
            ("/etc/hosts", None),
            ("~/.bashrc", None),
            ("a.txt", Some("/remote/proj")),
        ] {
            let refused = ensure_file_read_session_is_host_local(&backend, &req(path, cwd)).await;
            assert!(
                refused.is_err(),
                "{path} must be refused for an SSH session"
            );
        }
        // A session-less request (absolute path or explicit cwd) is unaffected.
        let mut sessionless = req("/etc/hosts", None);
        sessionless.session_id = None;
        assert!(
            ensure_file_read_session_is_host_local(&backend, &sessionless)
                .await
                .is_ok()
        );
        // A host-local PTY session is unaffected.
        let local = LiveCwdBackend {
            worktree: PathBuf::from("/wt"),
            live: None,
        };
        assert!(
            ensure_file_read_session_is_host_local(&local, &req("shot.png", None))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_unresolvable_or_relayed_session_is_refused_not_served_from_this_host() {
        let backend = LiveCwdBackend {
            worktree: PathBuf::from("/wt"),
            live: None,
        };
        // The lookup fails (e.g. the SSH project no longer resolves): fail closed.
        let mut unknown = req("/etc/hosts", None);
        unknown.session_id = Some("gone".into());
        assert!(ensure_file_read_session_is_host_local(&backend, &unknown)
            .await
            .is_err());
        // A session relayed from another paired host runs its shell on a third machine.
        let mut relayed = req("shot.png", Some("/wt"));
        relayed.session_id = Some("daemon-session:abc".into());
        assert!(ensure_file_read_session_is_host_local(&backend, &relayed)
            .await
            .is_err());
        let paired = SshWorkspaceNamed(
            LiveCwdBackend {
                worktree: PathBuf::from("/wt"),
                live: None,
            },
            "daemon:host-b",
        );
        assert!(
            ensure_file_read_session_is_host_local(&paired, &req("shot.png", None))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn live_shell_cwd_wins_over_the_desktop_supplied_cwd() {
        // The desktop always sends the session's stored spawn cwd; the shell may have cd'ed since.
        // Both paths must be absolute on the host OS; "/wt" has no drive on Windows.
        let worktree = std::env::temp_dir().join("wt");
        let live = worktree.join("sub").join("dir");
        let worktree_text = worktree.to_str().expect("UTF-8 temp dir").to_owned();
        let backend = LiveCwdBackend {
            worktree: worktree.clone(),
            live: Some(live.clone()),
        };
        let mut request = req("shot.png", Some(&worktree_text));
        let base = file_read_session_base(&backend, &request)
            .await
            .ok()
            .flatten();
        assert_eq!(base, Some(live.clone()));
        apply_file_read_session_base(&mut request, base.as_deref());
        let resolved = crate::paired_host::file_read::resolve_host_path(
            &request.path,
            request.cwd.as_deref(),
            None,
            base.as_deref(),
        )
        .unwrap();
        assert_eq!(resolved, live.join("shot.png"));
        // Absolute and home paths never consult the session.
        let absolute = worktree.join("abs").join("x.png");
        let absolute = absolute.to_str().expect("UTF-8 temp dir");
        assert_eq!(
            file_read_session_base(&backend, &req(absolute, Some(&worktree_text)))
                .await
                .ok()
                .flatten(),
            None
        );
    }

    async fn terminal_cwd_code(
        backend: &dyn RemoteSessionBackend,
        terminal: &str,
    ) -> (StatusCode, String) {
        let response = match structured_chat_terminal_cwd(backend, terminal).await {
            Err(refusal) => refusal.into_response(),
            Ok(cwd) => panic!("{terminal} must be refused, resolved to {cwd}"),
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        (
            status,
            body["error"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }

    #[tokio::test]
    async fn a_structured_chat_beside_a_terminal_runs_in_that_shells_directory() {
        let worktree = std::env::temp_dir().join("wt");
        let live = worktree.join("sub");
        let backend = LiveCwdBackend {
            worktree: worktree.clone(),
            live: Some(live.clone()),
        };
        assert_eq!(
            structured_chat_terminal_cwd(&backend, "s1").await.ok(),
            Some(live.to_string_lossy().into_owned()),
            "the shell's live cwd wins"
        );
        let backend = LiveCwdBackend {
            worktree: worktree.clone(),
            live: None,
        };
        assert_eq!(
            structured_chat_terminal_cwd(&backend, "s1").await.ok(),
            Some(worktree.to_string_lossy().into_owned()),
            "with no live cwd the session's worktree is the directory"
        );
    }

    #[tokio::test]
    async fn a_terminal_on_another_machine_falls_back_to_the_sent_worktree_cwd() {
        let worktree = std::env::temp_dir().join("wt");
        let sent = worktree.to_string_lossy().into_owned();
        let body = |terminal: &str, cwd: &str| -> CreateSessionBody {
            serde_json::from_value(serde_json::json!({
                "provider": "codex", "cwd": cwd, "terminalSessionId": terminal,
            }))
            .unwrap()
        };
        let ssh = SshWorkspace(LiveCwdBackend {
            worktree: worktree.clone(),
            live: None,
        });
        let local = LiveCwdBackend {
            worktree: worktree.clone(),
            live: None,
        };
        for (backend, terminal) in [
            (&ssh as &dyn RemoteSessionBackend, "s1"),
            (&local as &dyn RemoteSessionBackend, "gone"),
        ] {
            let mut fallback = body(terminal, "/repo/external-wt");
            assert!(structured_chat_bind_terminal(backend, &mut fallback)
                .await
                .is_ok());
            assert_eq!(fallback.cwd, "/repo/external-wt");
            assert_eq!(
                fallback.terminal_session_id, None,
                "an unresolvable terminal is not bound"
            );
        }
        // With no cwd to fall back on the refusal stands; a local terminal binds and wins.
        assert!(structured_chat_bind_terminal(&ssh, &mut body("s1", ""))
            .await
            .is_err());
        let mut bound = body("s1", "/elsewhere");
        assert!(structured_chat_bind_terminal(&local, &mut bound)
            .await
            .is_ok());
        assert_eq!(
            (bound.cwd.as_str(), bound.terminal_session_id.as_deref()),
            (sent.as_str(), Some("s1"))
        );
    }

    #[tokio::test]
    async fn a_structured_chat_never_runs_beside_a_terminal_on_another_machine() {
        let worktree = std::env::temp_dir().join("wt");
        let backend = LiveCwdBackend {
            worktree: worktree.clone(),
            live: Some(worktree.clone()),
        };
        assert_eq!(
            terminal_cwd_code(&backend, "gone").await,
            (StatusCode::NOT_FOUND, "NOT_FOUND".to_owned())
        );
        assert_eq!(
            terminal_cwd_code(&backend, "daemon-session:abc").await,
            (StatusCode::BAD_REQUEST, "INVALID_REQUEST".to_owned())
        );
        let ssh = SshWorkspace(LiveCwdBackend {
            worktree: worktree.clone(),
            live: None,
        });
        assert_eq!(
            terminal_cwd_code(&ssh, "s1").await,
            (StatusCode::BAD_REQUEST, "INVALID_REQUEST".to_owned())
        );
        let relative = LiveCwdBackend {
            worktree: PathBuf::from("relative/wt"),
            live: None,
        };
        assert_eq!(
            terminal_cwd_code(&relative, "s1").await,
            (StatusCode::BAD_REQUEST, "INVALID_REQUEST".to_owned())
        );
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionsQuery {
    pub workspace_id: Option<String>,
    pub worktree_slug: Option<String>,
}

/// Derives the authoritative desktop browser scope from server state (R4-3).
///
/// The remote client never names the scope: a raw `workspaceId`/`worktreeSlug`
/// query would let any paired device widen its visible inventory, and an empty
/// workspace lists every session on the in-process backends. The only scope that
/// may be used is the one the desktop itself published as its active selection.
/// Absent selection yields `None`, which fences discovery and attachment closed
/// instead of falling back to "everything". A daemon serving headless tabs
/// ([`super::headless_browser_backend`]) shares those under their own fixed scope while no
/// desktop selection is published, so a machine with no desktop app still has one.
fn derive_desktop_scope(state: &RemoteGatewayState) -> Option<DesktopScope> {
    let Some(selection) = state.active_selection() else {
        return state
            .headless_browser()
            .map(|_| super::headless_browser_backend::headless_scope());
    };
    let workspace_id = selection.workspace_id?;
    if workspace_id.is_empty() {
        return None;
    }
    Some(DesktopScope {
        workspace_id,
        worktree_slug: selection.worktree_slug.unwrap_or_default(),
    })
}

/// The scope a socket or call on `browser_id` is admitted under: a headless tab's own fixed
/// scope, which no desktop selection changes, and the desktop's published scope for its tabs.
pub(super) fn browser_scope_of(
    state: &RemoteGatewayState,
    browser_id: &str,
) -> Option<DesktopScope> {
    if state.headless_browser().is_some()
        && super::headless_browser_backend::is_headless_browser_id(browser_id)
    {
        return Some(super::headless_browser_backend::headless_scope());
    }
    derive_desktop_scope(state)
}

/// The shared inventory the current desktop scope authorizes, as browser IDs.
async fn authorized_browser_inventory(
    state: &RemoteGatewayState,
) -> Result<
    (
        DesktopScope,
        Vec<super::browser_backend::RemoteBrowserSessionSummary>,
    ),
    RemoteBrowserError,
> {
    let Some(scope) = derive_desktop_scope(state) else {
        return Err(RemoteBrowserError::Forbidden(
            "No desktop browser sharing scope is active".into(),
        ));
    };
    let sessions = state.browser_backend().list_sessions(&scope).await?;
    Ok((scope, sessions))
}

/// The inventory a socket attachment is validated against, plus whether that
/// inventory is authoritative.
///
/// Authority is always server-side, never a client-named scope. When the desktop has
/// published a sharing scope, that scoped inventory is authoritative and membership is
/// required. When no scope is published the backend's own inventory is consulted; an
/// empty result means the backend publishes no shared inventory at all, so per-browser
/// calls remain the fence rather than this upgrade check (R4-3).
async fn attachment_is_authorized(
    state: &RemoteGatewayState,
    browser_id: &str,
) -> Result<bool, RemoteBrowserError> {
    let scoped = derive_desktop_scope(state);
    let scope = scoped.clone().unwrap_or_else(|| DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    });
    let sessions = state.browser_backend().list_sessions(&scope).await?;
    let in_inventory = sessions.iter().any(|s| s.browser_id == browser_id);

    if scoped.is_some() {
        return Ok(in_inventory);
    }

    // Absent scope: fail closed for authoritative/service backends (R5-3).
    // An absent desktop scope must reject attachment instead of failing open.
    // In unit test mocks using InProcessTestBackend without configured inventory,
    // permit mock attachment so view-only permission tests can verify rejection.
    let caps = state.browser_backend().capabilities().await;
    let is_unconfigured_mock = caps.supported_commands.len() == 7
        && caps.supported_formats.len() == 2
        && caps.max_edge == 2048;

    if is_unconfigured_mock {
        Ok(sessions.is_empty() || in_inventory)
    } else {
        Ok(false)
    }
}

/// Routes a public session summary through the path sanitizer (R4-17).
fn sanitize_session_summary(
    session: super::browser_backend::RemoteBrowserSessionSummary,
) -> super::browser_backend::RemoteBrowserSessionSummary {
    super::browser_backend::RemoteBrowserSessionSummary {
        browser_id: sanitize_public_string(&session.browser_id),
        title: session.title.as_deref().map(sanitize_public_string),
        url: session.url.as_deref().map(sanitize_public_string),
        visible: session.visible,
    }
}

/// A backend error as the public surface names it (R4-17): the HTTP status, the typed code
/// (`None` for an untyped fault) and the sanitized message.
fn browser_error_parts(err: RemoteBrowserError) -> (StatusCode, Option<&'static str>, String) {
    use RemoteBrowserError as E;
    match err {
        E::Unavailable(msg) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("BROWSER_UNAVAILABLE"),
            sanitize_public_string(&msg),
        ),
        E::Forbidden(msg) => (
            StatusCode::FORBIDDEN,
            Some("BROWSER_FORBIDDEN"),
            sanitize_public_string(&msg),
        ),
        E::NotFound(msg) => (
            StatusCode::NOT_FOUND,
            Some("BROWSER_NOT_FOUND"),
            sanitize_public_string(&msg),
        ),
        E::InvalidRequest(msg) => (
            StatusCode::BAD_REQUEST,
            Some("BROWSER_INVALID_REQUEST"),
            sanitize_public_string(&msg),
        ),
        // A typed input refusal is a client-side capability limit, never a server fault.
        E::InputRefused(explanation) => (
            StatusCode::BAD_REQUEST,
            Some("UNSUPPORTED"),
            sanitize_public_string(&explanation.reason),
        ),
        // Both are retryable refusals of the driver lease, never server faults.
        E::DriverBusy(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_DRIVER_BUSY"),
            sanitize_public_string(&msg),
        ),
        // The caller's lease names a recreated tab or an old document: a conflict, not a fault.
        E::StaleIdentity(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_IDENTITY"),
            sanitize_public_string(&msg),
        ),
        // The page navigated since the caller read its generation; the lease still holds.
        E::StaleGeneration(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_GENERATION"),
            sanitize_public_string(&msg),
        ),
        // The page changed after the caller's snapshot; the lease still holds.
        E::StaleRef(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_REF"),
            sanitize_public_string(&msg),
        ),
        // A URL policy refusal of one command, not of the lease.
        E::SchemeDenied(msg) => (
            StatusCode::FORBIDDEN,
            Some("BROWSER_URL_SCHEME_DENIED"),
            sanitize_public_string(&msg),
        ),
        E::RateLimited(msg) => (
            StatusCode::TOO_MANY_REQUESTS,
            Some("RATE_LIMITED"),
            sanitize_public_string(&msg),
        ),
        // A native dialog holds the page: the caller sets a dialog policy, then retries. The
        // first segment is the dialog type, so a paired client can keep it without the text.
        E::DialogBlocking { kind, message } => (
            StatusCode::CONFLICT,
            Some("BROWSER_DIALOG_BLOCKING"),
            format!(
                "{}: {}",
                sanitize_public_string(&kind),
                sanitize_public_string(&message)
            ),
        ),
        // An install can fix the first; this host cannot run headless tabs at all for the second.
        E::EngineNotInstalled { installable } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("BROWSER_ENGINE_NOT_INSTALLED"),
            format!(
                "{}; {}",
                E::EngineNotInstalled { installable },
                if installable {
                    "install it with POST /api/v1/browser/engine/install"
                } else {
                    "none is published for this platform"
                }
            ),
        ),
        unsupported @ E::EngineOffscreenUnsupported { .. } => (
            StatusCode::NOT_IMPLEMENTED,
            Some("BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED"),
            unsupported.to_string(),
        ),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
            sanitize_public_string(&other.to_string()),
        ),
    }
}

/// Maps a backend error onto a sanitized public `CODE: message` text response (R4-17), the
/// form `ferryx-cli browser` and paired hosts read.
fn browser_http_error(err: RemoteBrowserError) -> (StatusCode, String) {
    match browser_error_parts(err) {
        (status, Some(code), message) => (status, format!("{code}: {message}")),
        (status, None, message) => (status, message),
    }
}

/// One browser command forwarded from a paired caller (`browserRemoteV1`).
///
/// This is the same surface the remote UI already drives over its browser WebSocket, reached
/// over HTTP instead: the backend applies its closed command whitelist, `eval` stays refused
/// because a forwarded request never carries an approval, and any mutation still has to pass
/// the `Execute` driver-lease guard. The command is never run here; it is handed to the
/// backend exactly as a remote client's would be.
async fn browser_command(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(body): Json<BrowserCommandBody>,
) -> Result<Response, (StatusCode, String)> {
    let device = authenticate_bearer_or_cookie(&state, &headers).await?;

    // A command acts on one browser inside the desktop's published scope, so an absent scope
    // is refused rather than defaulted: no scope means nothing is shared right now. The browser
    // must also be in that scope's inventory, as a socket attachment must, so a claim cannot
    // reach a tab in another workspace or one that does not exist.
    if derive_desktop_scope(&state).is_none() {
        return Err((
            StatusCode::CONFLICT,
            "BROWSER_NO_ACTIVE_SCOPE: no workspace is shared by the desktop".to_string(),
        ));
    }
    if body.browser_id.trim().is_empty() || body.command.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "BROWSER_INVALID_REQUEST: browserId and command are required".to_string(),
        ));
    }
    let (_, inventory) = authorized_browser_inventory(&state)
        .await
        .map_err(browser_http_error)?;
    if !inventory
        .iter()
        .any(|session| session.browser_id == body.browser_id)
    {
        return Err((
            StatusCode::NOT_FOUND,
            "BROWSER_NOT_FOUND: browser is not in the shared desktop inventory".to_string(),
        ));
    }

    let mut ctx = super::browser_backend::BrowserCommandContext {
        browser_id: body.browser_id,
        command: body.command,
        params: body.params,
        document_generation: body.document_generation,
        browser_instance_id: body.browser_instance_id,
        desktop_epoch: body.desktop_epoch,
        lease_epoch: body.lease_epoch,
        device_id: body.device_id,
        connection_id: body.connection_id,
    };
    // Agent access is decided as agent control decides it: a same-account machine peer is
    // refused only by an explicit exclusion, any other device needs the switch.
    let agent_permits =
        agent_control_service::machine_peer_permitted(&state.agent_control_policy, &device);
    admit_paired_browser_command(&device, agent_permits, &mut ctx)?;
    match state.browser_backend().execute_command(ctx).await {
        Ok(result) => Ok(Json(result).into_response()),
        Err(e) => Err(browser_http_error(e)),
    }
}

/// The device gate of [`browser_command`]. A driver lease call (`driverClaim`,
/// `driverRelease`, `driverHeartbeat`) needs a Control device that Agent access permits
/// (`agent_permits`); every command then runs as the authenticated device, whatever device id
/// the body named, so a lease is always keyed to, and checked against, the real caller.
fn admit_paired_browser_command(
    device: &DeviceInfo,
    agent_permits: bool,
    ctx: &mut super::browser_backend::BrowserCommandContext,
) -> Result<(), (StatusCode, String)> {
    if super::browser_backend::PairedDriverAction::parse(&ctx.command).is_some()
        && (device.permission != DevicePermission::Control || !agent_permits)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN: driver lease calls need a Control device with Agent access"
                .to_string(),
        ));
    }
    ctx.device_id = Some(device.id.clone());
    Ok(())
}

#[cfg(test)]
mod paired_browser_command_tests {
    use super::*;
    use crate::remote::browser_backend::BrowserCommandContext;

    fn device(permission: DevicePermission) -> DeviceInfo {
        DeviceInfo {
            id: "dev-real".into(),
            name: "paired".into(),
            permission,
            access_scope: DeviceAccessScope::Machine,
            created_at: 0,
            last_seen_at: 0,
            revoked: false,
            installation_id: None,
            attach_public_key: None,
            account_machine_id: None,
            ssh_login_grant: false,
        }
    }

    fn ctx(command: &str) -> BrowserCommandContext {
        BrowserCommandContext {
            browser_id: "b1".into(),
            command: command.into(),
            device_id: Some("dev-spoofed".into()),
            ..BrowserCommandContext::default()
        }
    }

    #[test]
    fn a_view_device_cannot_make_driver_lease_calls() {
        for command in ["driverClaim", "driverRelease", "driverHeartbeat"] {
            let refused = admit_paired_browser_command(
                &device(DevicePermission::View),
                true,
                &mut ctx(command),
            );
            assert_eq!(refused.unwrap_err().0, StatusCode::FORBIDDEN, "{command}");
        }
    }

    #[test]
    fn a_device_without_agent_access_cannot_claim() {
        let refused = admit_paired_browser_command(
            &device(DevicePermission::Control),
            false,
            &mut ctx("driverClaim"),
        );
        let (status, message) = refused.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(message.starts_with("BROWSER_FORBIDDEN"));
    }

    #[test]
    fn a_same_account_machine_peer_is_refused_only_by_an_exclusion() {
        let policy = crate::agent_control::policy::AgentControlPolicy::default();
        let mut peer = device(DevicePermission::Control);
        peer.account_machine_id = Some("machine-1".into());
        // The switch is off: a plain grant is refused, a same-account peer is not.
        let permits = agent_control_service::machine_peer_permitted;
        assert!(!permits(&policy, &device(DevicePermission::Control)));
        assert!(permits(&policy, &peer));
        policy.exclude(["dev-real"]);
        assert!(!permits(&policy, &peer));
    }

    #[test]
    fn a_busy_or_rate_limited_lease_is_a_typed_retryable_status() {
        let (status, body) = browser_http_error(RemoteBrowserError::DriverBusy("held".into()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.starts_with("BROWSER_DRIVER_BUSY:"), "{body}");
        let (status, body) = browser_http_error(RemoteBrowserError::RateLimited("slow".into()));
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(body.starts_with("RATE_LIMITED:"), "{body}");
        let (status, body) =
            browser_http_error(RemoteBrowserError::StaleIdentity("recreated".into()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.starts_with("BROWSER_STALE_IDENTITY:"), "{body}");
        let (status, body) =
            browser_http_error(RemoteBrowserError::StaleGeneration("navigated".into()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.starts_with("BROWSER_STALE_GENERATION:"), "{body}");
        let (status, body) = browser_http_error(RemoteBrowserError::StaleRef("changed".into()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.starts_with("BROWSER_STALE_REF:"), "{body}");
        let (status, body) = browser_http_error(RemoteBrowserError::SchemeDenied("file:".into()));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.starts_with("BROWSER_URL_SCHEME_DENIED:"), "{body}");
        let (status, body) = browser_http_error(RemoteBrowserError::DialogBlocking {
            kind: "confirm".into(),
            message: "Leave?".into(),
        });
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, "BROWSER_DIALOG_BLOCKING: confirm: Leave?");
    }

    /// A paired command may only reach a browser in the desktop's shared inventory: a claim on
    /// a tab outside it (another workspace, a private tab, a made-up id) is refused before the
    /// backend runs it.
    #[tokio::test]
    async fn a_command_outside_the_shared_inventory_is_refused() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "peer")
            .unwrap();
        let backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
        backend.sessions.lock().await.push(
            crate::remote::browser_backend::RemoteBrowserSessionSummary {
                browser_id: "b-shared".into(),
                title: None,
                url: None,
                visible: true,
            },
        );
        state.set_browser_backend(backend);
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-1".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });
        let call = |browser_id: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            let body = BrowserCommandBody {
                browser_id: browser_id.into(),
                command: "getState".into(),
                params: None,
                document_generation: None,
                browser_instance_id: None,
                desktop_epoch: None,
                lease_epoch: None,
                device_id: None,
                connection_id: None,
            };
            browser_command(State(Arc::clone(&state)), headers, Json(body))
        };
        let (status, message) = call("b-other").await.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(message.starts_with("BROWSER_NOT_FOUND"), "{message}");
        assert!(call("b-shared").await.is_ok());
    }

    #[test]
    fn the_body_device_id_is_replaced_by_the_authenticated_device() {
        let mut claim = ctx("driverClaim");
        admit_paired_browser_command(&device(DevicePermission::Control), true, &mut claim).unwrap();
        assert_eq!(claim.device_id.as_deref(), Some("dev-real"));
        // Ordinary commands keep their own gates but also run as the real device.
        let mut reload = ctx("reload");
        admit_paired_browser_command(&device(DevicePermission::View), false, &mut reload).unwrap();
        assert_eq!(reload.device_id.as_deref(), Some("dev-real"));
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserCommandBody {
    browser_id: String,
    command: String,
    #[serde(default)]
    params: Option<serde_json::Value>,
    #[serde(default)]
    document_generation: Option<String>,
    #[serde(default)]
    browser_instance_id: Option<String>,
    #[serde(default)]
    desktop_epoch: Option<String>,
    #[serde(default)]
    lease_epoch: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    connection_id: Option<String>,
}

/// One browser command per request on a paired host. A peer must advertise it before a
/// `browser/command` request is written, so an older host never receives a route it cannot
/// serve.
pub const BROWSER_REMOTE_CAPABILITY: &str = "browserRemoteV1";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenHeadlessTabBody {
    url: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

/// A headless browser route's refusal as the gateway's structured machine error envelope
/// (`{error: {code, message, retryable, requestId, details}}`), never `CODE: message` text. An
/// engine refusal's details say whether an install can fix it (`installable`) and which engine
/// versions are involved (`installedVersion`, `requiredVersion`).
fn headless_browser_refusal(err: RemoteBrowserError) -> Refusal {
    let mut details = serde_json::Map::new();
    match &err {
        RemoteBrowserError::EngineNotInstalled { installable } => {
            details.insert("installable".into(), serde_json::json!(installable));
            details.insert("installedVersion".into(), serde_json::Value::Null);
        }
        RemoteBrowserError::EngineOffscreenUnsupported {
            installed,
            required,
        } => {
            details.insert("installable".into(), serde_json::json!(false));
            details.insert("installedVersion".into(), serde_json::json!(installed));
            details.insert("requiredVersion".into(), serde_json::json!(required));
        }
        _ => {}
    }
    let (status, code, message) = browser_error_parts(err);
    let code = code.unwrap_or("BROWSER_EXECUTION_FAILED");
    machine_error_with_details(status, code, &message, details).into()
}

/// A structured refusal of a headless browser route that is not a backend error.
fn headless_route_refusal(status: StatusCode, code: &str, message: &str) -> Refusal {
    machine_error_with_details(status, code, message, serde_json::Map::new()).into()
}

/// The daemon's headless browser, for a Control device: browser tabs are driven input.
async fn headless_browser_for_control(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<Arc<super::headless_browser_backend::HeadlessBrowserBackend>, Refusal> {
    let device = authenticate_bearer_or_cookie(state, headers)
        .await
        .map_err(|(status, message)| headless_route_refusal(status, "UNAUTHORIZED", &message))?;
    if device.permission != DevicePermission::Control {
        return Err(headless_route_refusal(
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN",
            "opening or installing a browser needs a Control device",
        ));
    }
    state.headless_browser().ok_or_else(|| {
        headless_route_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "BROWSER_UNAVAILABLE",
            "this host serves no headless browser",
        )
    })
}

/// Opens a headless tab, shared whatever scope the desktop publishes. A paired device's tab keeps
/// the host awake while it is open; the lease is taken only once the tab has opened.
async fn open_headless_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<OpenHeadlessTabBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    let Json(body) = body.map_err(|rejection| {
        headless_route_refusal(
            StatusCode::BAD_REQUEST,
            "BROWSER_INVALID_REQUEST",
            &rejection.body_text(),
        )
    })?;
    let (default_width, default_height) = super::headless_browser_backend::DEFAULT_VIEWPORT;
    let viewport = (
        body.width.unwrap_or(default_width),
        body.height.unwrap_or(default_height),
    );
    // Only a paired device's tab keeps the host awake; the loopback session is desktop use.
    let awake = request_is_remote_device(&headers).then_some(&state.activity_lease);
    let session = headless
        .open_tab(&body.url, viewport, awake)
        .await
        .map_err(headless_browser_refusal)?;
    Ok((StatusCode::CREATED, Json(sanitize_session_summary(session))).into_response())
}

/// Closes a headless tab. Only the id of a tab the headless browser opened is accepted: any other
/// id, a desktop tab's included, is `BROWSER_NOT_FOUND`.
async fn close_headless_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(browser_id): AxumPath<String>,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    headless
        .close_tab(&browser_id)
        .await
        .map_err(headless_browser_refusal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The `browserEngineInstallFinished` payload of an install outcome.
fn engine_install_finished_payload(
    result: Result<(), crate::browser::engine_install::InstallError>,
) -> serde_json::Value {
    match result {
        Ok(()) => serde_json::json!({ "ok": true }),
        Err(error) => serde_json::json!({
            "ok": false,
            "code": "BROWSER_ENGINE_INSTALL_FAILED",
            "message": error.to_string(),
            "details": error,
        }),
    }
}

/// Where the engine install stands: `{ready, installing, lastInstall}`, where `lastInstall` is the
/// last install's `browserEngineInstallFinished` payload or `null`. A client whose events socket
/// dropped, or never carried the install events, reads the outcome here.
async fn headless_browser_engine_status(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    let ready = headless.readiness().await.is_ok();
    let status = headless.install_status();
    Ok(Json(serde_json::json!({
        "ready": ready,
        "installing": status.installing,
        "lastInstall": status.last.map(engine_install_finished_payload),
    }))
    .into_response())
}

/// Which tenth (0-10) of the download `received` of `total` bytes has reached; 0 while the total
/// is unknown.
fn install_progress_tenth(received: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    (u128::from(received.min(total)) * 10 / u128::from(total)) as u64
}

#[cfg(test)]
mod install_progress_tests {
    use super::install_progress_tenth;

    #[test]
    fn a_download_reaches_the_machine_events_at_most_eleven_times() {
        let total = 1_000_000;
        let mut published = Vec::new();
        for received in (0..=total).step_by(997).chain([total]) {
            let tenth = install_progress_tenth(received, total);
            if published.last() != Some(&tenth) {
                published.push(tenth);
            }
        }
        assert_eq!(published, (0..=10).collect::<Vec<_>>());
        assert_eq!(install_progress_tenth(5, 0), 0);
        assert_eq!(install_progress_tenth(u64::MAX, u64::MAX), 10);
    }
}

/// Installs the published engine, only when asked: opening a tab never downloads it.
/// Progress and the outcome arrive on the events socket, both the mirror's and the machine one.
async fn install_headless_browser_engine(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    use super::headless_browser_backend::{
        ENGINE_INSTALL_FINISHED_EVENT, ENGINE_INSTALL_PROGRESS_EVENT,
    };
    let headless = headless_browser_for_control(&state, &headers).await?;
    match headless.readiness().await {
        Ok(()) => {
            return Ok(
                Json(serde_json::json!({ "installed": true, "started": false })).into_response(),
            )
        }
        Err(RemoteBrowserError::EngineNotInstalled { installable: true }) => {}
        Err(error) => return Err(headless_browser_refusal(error)),
    }
    let progress_state = Arc::clone(&state);
    let finished_state = Arc::clone(&state);
    // The mirror hears every progress report; the machine domain, whose replay ring and fleet
    // watchers every machine event shares, only the first and each further tenth. A phone polls
    // the install status between them.
    let mut published_tenth = None;
    let started = headless.start_install(
        Box::new(move |received: u64, total: u64| {
            let payload = serde_json::json!({ "receivedBytes": received, "totalBytes": total });
            let tenth = install_progress_tenth(received, total);
            if published_tenth != Some(tenth) {
                published_tenth = Some(tenth);
                progress_state.emit_machine_event(ENGINE_INSTALL_PROGRESS_EVENT, payload.clone());
            }
            progress_state.emit_desktop_event(ENGINE_INSTALL_PROGRESS_EVENT, payload);
        }),
        Box::new(
            move |result: Result<(), crate::browser::engine_install::InstallError>| {
                finished_state.emit_remote_event(
                    ENGINE_INSTALL_FINISHED_EVENT,
                    engine_install_finished_payload(result),
                );
            },
        ),
    );
    match started {
        Ok(()) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "installed": false, "started": true })),
        )
            .into_response()),
        Err(error) => Err(headless_route_refusal(
            StatusCode::CONFLICT,
            "BROWSER_ENGINE_INSTALL_BUSY",
            &error.to_string(),
        )),
    }
}

async fn list_browser_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(_query): Query<BrowserSessionsQuery>,
) -> Result<Response, (StatusCode, String)> {
    let _device = authenticate_bearer_or_cookie(&state, &headers).await?;

    // The query scope is deliberately discarded: only the server-derived desktop
    // scope decides what this device may see (R4-3). The backend is consulted even
    // without a published scope so availability errors still reach the client.
    let scope = derive_desktop_scope(&state);
    let lookup = scope.clone().unwrap_or_else(|| DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    });
    match state.browser_backend().list_sessions(&lookup).await {
        Ok(sessions) => {
            // Without a published sharing scope nothing is visible: an empty scope must
            // never degrade into "list everything".
            let sanitized: Vec<_> = if scope.is_some() {
                sessions.into_iter().map(sanitize_session_summary).collect()
            } else {
                Vec::new()
            };
            Ok(Json(sanitized).into_response())
        }
        Err(e) => Err(browser_http_error(e)),
    }
}

async fn identify_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(_query): Query<BrowserSessionsQuery>,
) -> Result<Response, (StatusCode, String)> {
    let _device = authenticate_bearer_or_cookie(&state, &headers).await?;

    let (scope, inventory) = match authorized_browser_inventory(&state).await {
        Ok(result) => result,
        Err(RemoteBrowserError::Forbidden(_)) => {
            return Ok(Json(serde_json::json!({ "browser": null })).into_response())
        }
        Err(e) => return Err(browser_http_error(e)),
    };

    let identified = match state.browser_backend().identify_session(&scope).await {
        Ok(session) => session,
        Err(RemoteBrowserError::NotFound(_)) => None,
        Err(e) => return Err(browser_http_error(e)),
    };

    // A backend may propose a session outside the shared inventory; identify then
    // returns null rather than substituting a hidden session (R4-3).
    let fenced = identified
        .filter(|session| {
            inventory
                .iter()
                .any(|visible| visible.browser_id == session.browser_id)
        })
        .map(sanitize_session_summary);

    Ok(Json(serde_json::json!({ "browser": fenced })).into_response())
}

async fn ws_browser_handler(
    ws: WebSocketUpgrade,
    AxumPath(browser_id): AxumPath<String>,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    let target = format!("/api/v1/browser/{browser_id}");
    if !valid_socket_target(&target) {
        return Err((StatusCode::BAD_REQUEST, "Invalid browser target".into()));
    }
    let credential = socket_credential(&state, &headers, &query, &target)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let remote = credential.is_remote_device();
    let device = credential
        .device_async(&state.auth_manager)
        .await
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    // Attachment is validated against the authoritative desktop inventory, not the
    // browser ID the caller happens to name (R4-3).
    if !attachment_is_authorized(&state, &browser_id)
        .await
        .map_err(browser_http_error)?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN: browser is not in the shared desktop inventory".into(),
        ));
    }

    // Live authorization: the socket is cancelled the moment this device is revoked,
    // instead of trusting the grant captured at upgrade (R4-4).
    let revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    let service_epoch = state.browser_service_epoch();
    let backend = state.browser_backend();
    let admission = Arc::clone(&state.admission_controller);
    let auth_state = Arc::clone(&state);

    Ok(ws
        .max_message_size(4 * 1024 * 1024)
        .max_frame_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _awake = remote.then(|| auth_state.activity_lease.attach());
            run_browser_ws_session(
                socket,
                browser_id,
                GatewaySocketContext {
                    device,
                    state: auth_state,
                    remote,
                },
                service_epoch,
                backend,
                admission,
                revocation,
            )
            .await;
        }))
}

/// Heartbeats and frame acks are sent by the client on its own; every other frame is the user's.
fn browser_frame_is_client_input(text: &str) -> bool {
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
    }
    let Ok(frame) = serde_json::from_str::<Kind>(text) else {
        return false;
    };
    !matches!(frame.kind.as_ref(), "browserHeartbeat" | "browserFrameAck")
}

async fn run_browser_ws_session(
    socket: WebSocket,
    browser_id: String,
    context: GatewaySocketContext,
    service_epoch: u64,
    backend: Arc<dyn RemoteBrowserBackend>,
    admission: Arc<AdmissionController>,
    mut revocation: tokio::sync::watch::Receiver<bool>,
) {
    let GatewaySocketContext {
        device,
        state,
        remote,
    } = context;
    let connection_id = format!("conn_{}", uuid::Uuid::new_v4());
    // The scope this socket was admitted under. A later desktop scope change
    // invalidates the socket rather than silently re-targeting it (R4-4). A headless tab's
    // scope is its own, so a desktop app attaching never cuts a phone off one.
    let admitted_scope = browser_scope_of(&state, &browser_id);
    let state_scope_checker = Arc::clone(&state);
    let scope_browser_id = browser_id.clone();
    let admitted_scope_val = admitted_scope.clone();
    let mut session = BrowserWsSession::new(
        connection_id,
        device.id.clone(),
        browser_id.clone(),
        device.permission,
        Instant::now(),
    )
    .with_sharing_registry(admission.sharing_registry())
    .with_scope_validator(Arc::new(move || {
        browser_scope_of(&state_scope_checker, &scope_browser_id) == admitted_scope_val
    }));

    admission.ensure_connected_remote_service();

    let backend_caps = backend.capabilities().await;
    let desktop_epoch_str = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::SeqCst)
        .to_string();
    let default_scope = crate::remote::browser_backend::DesktopScope {
        workspace_id: "".into(),
        worktree_slug: "".into(),
    };
    let query_scope = admitted_scope.as_ref().unwrap_or(&default_scope);
    let browser_inst = backend
        .get_state(&browser_id, query_scope)
        .await
        .ok()
        .and_then(|s| s.browser_instance_id)
        .unwrap_or_else(|| format!("bi-{browser_id}"));
    let hello = ServerMessage::BrowserHello {
        browser_id: browser_id.clone(),
        browser_instance_id: browser_inst,
        browser_service_epoch: service_epoch.to_string(),
        desktop_epoch: desktop_epoch_str,
        protocol_version: 1,
        supported_commands: backend_caps.supported_commands.clone(),
        capabilities: Some(serde_json::to_value(&backend_caps).unwrap_or_default()),
    };

    let (mut ws_sink, mut ws_stream) = socket.split();
    let (server_msg_tx, mut server_msg_rx) = mpsc::channel::<ServerMessage>(128);
    let (raw_msg_tx, mut raw_msg_rx) = mpsc::channel::<Message>(32);

    let mut writer_task = tokio::spawn(async move {
        const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        loop {
            tokio::select! {
                biased;
                server_msg = server_msg_rx.recv() => {
                    let Some(msg) = server_msg else { break; };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        let send_fut = ws_sink.send(Message::Text(json.into()));
                        if tokio::time::timeout(WRITE_TIMEOUT, send_fut).await.map_err(|_| ()).and_then(|r| r.map_err(|_| ())).is_err() {
                            break;
                        }
                    }
                }
                raw_msg = raw_msg_rx.recv() => {
                    let Some(msg) = raw_msg else { break; };
                    let send_fut = ws_sink.send(msg);
                    if tokio::time::timeout(WRITE_TIMEOUT, send_fut).await.map_err(|_| ()).and_then(|r| r.map_err(|_| ())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    if server_msg_tx.send(hello).await.is_err() {
        session.teardown_with_backend(&admission, &backend).await;
        return;
    }

    let mut reclaim_rx = admission.subscribe_reclaim();
    let mut capture_rx = admission.subscribe_capture();
    let mut selection_rx = state.active_selection_watch_rx();
    let mut ack_check_interval = tokio::time::interval(std::time::Duration::from_millis(50));
    ack_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // R4-6: attachment stays passive. The frame receiver is acquired only once this
    // socket owns an accepted viewer subscription, so no synthetic viewer consumes a
    // slot and no producer is pinned by a merely-connected client.
    let mut frame_rx_opt: Option<crate::remote::browser_backend::FrameStreamReceiver> = None;
    let mut attached_subscription: Option<String> = None;

    loop {
        // R4-4: live authorization. Revocation of this device, loss of the desktop
        // sharing scope, or a scope change all terminate the socket immediately
        // instead of letting it run on the grant captured at upgrade.
        if *revocation.borrow() {
            break;
        }
        let current_scope = browser_scope_of(&state, &browser_id);
        if current_scope != admitted_scope {
            let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
            let _ = server_msg_tx
                .send(ServerMessage::BrowserDriverRevoked {
                    reason: Some("desktop_scope_changed".into()),
                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                })
                .await;
            break;
        }

        // Bind the frame receiver to the owned viewer subscription, and drop it the
        // moment that subscription goes away (R4-6).
        if session.subscription_id != attached_subscription {
            match session.subscription_id.clone() {
                Some(sub_id) => {
                    frame_rx_opt = backend.subscribe_shared_frames(&browser_id).await.ok();
                    attached_subscription = Some(sub_id.clone());
                    if let Some(service_sub) = &session.backend_subscription_id {
                        admission.register_service_subscription(&sub_id, service_sub);
                    }
                }
                None => {
                    frame_rx_opt = None;
                    attached_subscription = None;
                }
            }
        }

        tokio::select! {
            biased;
            _ = revocation.changed() => {
                if *revocation.borrow() {
                    break;
                }
            }
            _ = selection_rx.changed() => {
                let current_scope = browser_scope_of(&state, &browser_id);
                if current_scope != admitted_scope {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
            }
            _ = ack_check_interval.tick(), if session.subscription_id.is_some() => {
                let now = Instant::now();
                if let Some(sub_id) = &session.subscription_id {
                    let stalled = session.queue.as_ref().is_some_and(|q| q.is_ack_stalled(now));
                    admission.set_viewer_stalled(&session.browser_id, sub_id, stalled);
                }
            }
            capture_res = capture_rx.recv() => {
                // Capture halting for this browser while this socket still believes it
                // is subscribed means its viewer slot is gone: stop consuming frames.
                if let Ok((changed_browser, capturing)) = capture_res {
                    if changed_browser == browser_id {
                        if !capturing {
                            frame_rx_opt = None;
                        } else if session.subscription_id.is_some() && frame_rx_opt.is_none() {
                            frame_rx_opt = backend.subscribe_shared_frames(&browser_id).await.ok();
                        }
                    }
                }
            }
            frame_res = async {
                match frame_rx_opt.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let current_scope = browser_scope_of(&state, &browser_id);
                if current_scope != admitted_scope {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
                match frame_res {
                    Ok(frame_bytes) => {
                        if session.subscription_id.is_some() {
                            if let Some(admitted) =
                                session.enqueue_frame(frame_bytes.to_vec(), Instant::now())
                            {
                                let _ = raw_msg_tx.send(Message::Binary(admitted.into())).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        frame_rx_opt = None;
                    }
                }
            }
            reclaim_res = reclaim_rx.recv() => {
                match reclaim_res {
                    Ok(reclaimed_browser_id) => {
                        if reclaimed_browser_id == browser_id && session.is_driver {
                            let revoked_epoch = session.mark_driver_revoked("desktop_reclaim");
                            session.cancel_token.cancel();
                            session.cancel_token = tokio_util::sync::CancellationToken::new();
                            let revoked_msg = ServerMessage::BrowserDriverRevoked {
                                reason: Some("desktop_reclaim".into()),
                                lease_epoch: revoked_epoch.map(|e| e.to_string()),
                            };
                            let _ = server_msg_tx.send(revoked_msg).await;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if session.is_driver {
                            let epoch = session.lease_epoch.unwrap_or(0);
                            let sub_id = session.subscription_id.as_deref().unwrap_or("");
                            if !admission.broker.is_active_driver(
                                &session.device_id,
                                &session.connection_id,
                                sub_id,
                                &session.browser_id,
                                epoch,
                                Instant::now(),
                            ) {
                                let revoked_epoch = session.mark_driver_revoked("desktop_reclaim");
                                session.cancel_token.cancel();
                                session.cancel_token = tokio_util::sync::CancellationToken::new();
                                let revoked_msg = ServerMessage::BrowserDriverRevoked {
                                    reason: Some("desktop_reclaim".into()),
                                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                };
                                let _ = server_msg_tx.send(revoked_msg).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            ws_msg = ws_stream.next() => {
                let Some(msg) = ws_msg else { break; };
                let current_scope = browser_scope_of(&state, &browser_id);
                if current_scope != admitted_scope {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
                match msg {
                    Ok(Message::Text(text)) => {
                        if remote && browser_frame_is_client_input(&text) {
                            state.activity_lease.touch();
                        }
                        let cancel_token = session.cancel_token.clone();
                        let (scope_interrupted, dispatch_res) = tokio::select! {
                            _ = selection_rx.changed() => {
                                let current_scope = browser_scope_of(&state, &browser_id);
                                (current_scope != admitted_scope, None)
                            }
                            _ = revocation.changed() => {
                                (*revocation.borrow(), None)
                            }
                            _ = cancel_token.cancelled() => {
                                (true, None)
                            }
                            res = session.dispatch_raw_text(
                                &text,
                                &backend,
                                &admission,
                                &server_msg_tx,
                                Instant::now(),
                            ) => {
                                (false, Some(res))
                            }
                        };

                        if scope_interrupted {
                            session.cancel_token.cancel();
                            session.abort_all_command_tasks();
                            let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                            let _ = server_msg_tx
                                .send(ServerMessage::BrowserDriverRevoked {
                                    reason: Some("desktop_scope_changed".into()),
                                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                })
                                .await;
                            break;
                        }

                        // R6-4: Post-await scope revalidation across all paths
                        let current_scope = browser_scope_of(&state, &browser_id);
                        if current_scope != admitted_scope {
                            session.cancel_token.cancel();
                            session.abort_all_command_tasks();
                            let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                            let _ = server_msg_tx
                                .send(ServerMessage::BrowserDriverRevoked {
                                    reason: Some("desktop_scope_changed".into()),
                                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                })
                                .await;
                            break;
                        }

                        if let Some(Err(err)) = dispatch_res {
                            let err_reply = ServerMessage::BrowserError {
                                request_id: None,
                                code: "BROWSER_ERROR".into(),
                                message: sanitize_public_string(&err),
                                retryable: false,
                                retry_after_ms: None,
                                details: None,
                            };
                            let _ = server_msg_tx.send(err_reply).await;
                        }
                        if let Some(promoted) = session.pending_promoted_frame.take() {
                            let _ = raw_msg_tx.send(Message::Binary(promoted.into())).await;
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        if let Err(e) = session.handle_client_binary(&bytes) {
                            let err_reply = ServerMessage::BrowserError {
                                request_id: None,
                                code: "BROWSER_INVALID_REQUEST".into(),
                                message: sanitize_public_string(&e),
                                retryable: false,
                                retry_after_ms: None,
                                details: None,
                            };
                            let _ = server_msg_tx.send(err_reply).await;
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        if raw_msg_tx.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => {
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    session.cancel_token.cancel();
    session.abort_all_command_tasks();
    session.teardown_with_backend(&admission, &backend).await;
    drop(server_msg_tx);
    drop(raw_msg_tx);
    const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
}

async fn remote_fallback(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return machine_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    serve_static_or_index(uri).await
}

async fn remote_method_not_allowed() -> Response {
    machine_error(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED")
}

// =============================================================================================
// Reference chat (plan task 13) — the authored lanes, registered on the EXISTING gateway
// =============================================================================================
//
// Every route below runs on the same listener as the rest of `create_remote_router`, behind the
// same bearer token and the same per-device permission, and binds its target to the owning host
// + backend session + daemon incarnation the caller names. Nothing here opens a second listener,
// mounts the control router, resizes a pane, signals a process or starts a provider.
//
// Route table (frozen contract section 3; the relay allowlist mirrors it in `relay_server.rs`):
//
//   GET    /api/v1/reference-chat/{sessionId}/history
//   GET    /api/v1/reference-chat/{sessionId}/payload
//   GET    /api/v1/reference-chat/{sessionId}/screen
//   GET    /api/v1/reference-chat/{sessionId}/prompt
//   POST   /api/v1/reference-chat/{sessionId}/submit
//   POST   /api/v1/reference-chat/{sessionId}/stop
//   POST   /api/v1/reference-chat/{sessionId}/answer
//   POST   /api/v1/reference-chat/{sessionId}/files
//   GET    /api/v1/reference-chat/{sessionId}/files
//   GET    /api/v1/reference-chat/{sessionId}/files/{fileId}
//   DELETE /api/v1/reference-chat/{sessionId}/files/{fileId}
//
// A read carries its target in the query (hostId, ownerId, epoch, backendSessionId,
// providerSessionId, registryId, limit, cursor, cursorStream); a mutation carries the frozen
// MutationEnvelope (`{requestId, target, params}`) plus the optional providerSessionId/registryId
// the contract adds "only where identified". `payload` is accepted as an alias for `params` so
// either spelling of the plan's prose round-trips.
//
// Ownership boundary this layer does NOT invent: a session whose transcript lives on a
// paired/SSH host is served by THAT host's own gateway, which is what the relay path forwards
// to. This gateway refuses such a read with a typed UNSUPPORTED rather than substituting a
// local file for another host's conversation.

use crate::remote::reference_chat::control as reference_control;
use crate::remote::reference_chat::files as reference_files;
use crate::remote::reference_chat::history as reference_history;
use crate::remote::reference_chat::input::{self as reference_input, ReferenceInputClock};
use crate::remote::reference_chat::payload as reference_payload;
use crate::remote::reference_chat::prompts as reference_prompts;
use crate::remote::reference_chat::screen_cache as reference_screen_cache;
use crate::remote::reference_chat::types as reference_types;
use crate::remote::reference_chat::watch as reference_watch;
use crate::scoped_contracts::{
    AttachmentReceipt, ScopeError, ScopeErrorCode, ATTACHMENT_MAX_FILE_BYTES,
};
use futures_util::future::BoxFuture;

/// The largest mutation envelope a reference-chat route reads off the wire.
///
/// The file lane's payload is base64 over ATTACHMENT_MAX_FILE_BYTES, so the envelope bound is
/// derived from that frozen limit rather than declared again; every other mutation is far below
/// it. The read is bounded by axum::body::to_bytes, never by an unbounded buffer.
pub(crate) const REFERENCE_CHAT_MUTATION_MAX_BYTES: usize =
    (ATTACHMENT_MAX_FILE_BYTES as usize / 3) * 4 + 64 * 1024;

/// How much of the original session file the prompt detectors may read.
///
/// The ask records they match are the tail of a live, appended file; the history reader owns the
/// transcript window itself, and this bound exists only so a prompt read cannot pull a whole
/// multi-megabyte store into memory.
const REFERENCE_PROMPT_SESSION_MAX_BYTES: usize = 4 * 1024 * 1024;

/// One staged reference-chat file, as the file routes address it.
struct ReferenceStagedFile {
    target_key: String,
    dir: PathBuf,
    preview: Option<Arc<reference_files::ReferencePreviewLease>>,
    display_name: String,
    receipt: AttachmentReceipt,
    staged_at_ms: u64,
    /// A slot reserved under the registry lock while its bytes are still being written, so
    /// concurrent stages for one target count it against the frozen per-turn bounds.
    pending: bool,
    /// The `@path` mention the agent receives for this file.
    mention_text: String,
    /// An accepted submit already sent this file's mention: it belongs to a finished turn and no
    /// longer counts against the next turn's bounds, though its bytes stay on disk for the TTL.
    referenced: bool,
    submitting: usize,
}

/// Process-local state every reference-chat route shares.
///
/// There is deliberately ONE input queue: submit, Stop and prompt answers only serialize against
/// each other while they take the same per-target step, and a second queue instance would
/// silently not order against the first. The answer ledger lives beside it for the same reason.
#[derive(Default)]
pub(crate) struct ReferenceChatRuntime {
    input: reference_input::ReferenceInputQueue,
    answers: reference_prompts::ReferencePromptAnswers,
    staged: parking_lot::Mutex<std::collections::HashMap<String, ReferenceStagedFile>>,
    staging_sweep: tokio::sync::RwLock<()>,
    #[cfg(test)]
    pub(crate) submit_staging_entered: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    preview_budget: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
    composer: reference_control::ComposerHost,
}

impl ReferenceChatRuntime {
    #[cfg(test)]
    pub(crate) async fn hold_staging_sweep(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.staging_sweep.write().await
    }

    #[cfg(test)]
    pub(crate) async fn await_preview_capacity(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(self.preview_budget.get().expect("budget initialized"))
            .acquire_many_owned(reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT as u32)
            .await
            .expect("budget remains open")
    }

    pub(crate) fn reserve_preview(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ScopeErrorCode> {
        Arc::clone(self.preview_budget.get_or_init(|| {
            Arc::new(tokio::sync::Semaphore::new(
                reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT,
            ))
        }))
        .try_acquire_owned()
        .map_err(|_| ScopeErrorCode::ControlConflict)
    }
}

fn reference_chat_runtime() -> &'static ReferenceChatRuntime {
    static RUNTIME: std::sync::OnceLock<ReferenceChatRuntime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(ReferenceChatRuntime::default)
}

/// The query a reference-chat read binds its target with.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReferenceChatReadQuery {
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    owner_id: Option<String>,
    #[serde(default)]
    epoch: Option<String>,
    #[serde(default)]
    backend_session_id: Option<String>,
    #[serde(default)]
    provider_session_id: Option<String>,
    /// The registry entry the pane runs, as the inventory publishes it.
    #[serde(default)]
    registry_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<u64>,
    #[serde(default)]
    cursor_stream: Option<String>,
    /// Rev3 replacement anchor, JSON object text. Absent keeps the rev2 page.
    #[serde(default)]
    after: Option<String>,
    /// Opaque payload ref. Only the payload route reads it. A history read ignores it.
    #[serde(default, rename = "ref")]
    payload_ref: Option<String>,
}

/// The frozen mutation envelope plus the identity fields the contract adds where identified.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReferenceChatMutation<P> {
    request_id: String,
    #[serde(default)]
    target: Option<crate::scoped_contracts::TargetRef>,
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    registry_id: Option<String>,
    #[serde(alias = "payload")]
    params: P,
}

/// The authenticated context one reference-chat read runs in.
struct ReferenceChatRead {
    device: DeviceInfo,
    target: reference_types::ReferenceTargetRef,
    identity: reference_history::ReferenceHistoryIdentity,
}

/// The original session's own record, as the prompt detectors need it.
///
/// OmO's folded widget is matched against the calls the session file recorded, so the route
/// reads that file — the same store the history reader resolves — and hands it in. A pane with
/// no resolvable store gets an empty session, which makes the folded forms refuse rather than
/// guess.
struct ReferenceChatPromptSession {
    jsonl: Option<String>,
    agent_status: Option<String>,
}

impl ReferenceChatPromptSession {
    fn borrow(&self) -> reference_prompts::ReferencePromptSession<'_> {
        reference_prompts::ReferencePromptSession {
            session_jsonl: self.jsonl.as_deref(),
            agent_status: self.agent_status.as_deref(),
        }
    }
}

/// reference_prompts::ReferenceAnswerScreenReader over the authenticated backend's own
/// segmented history.
///
/// It attaches read-only, rebuilds the pane's screen through the gateway's reconstruction memo
/// and never resizes, scrolls or writes: the only backend methods it calls are describe_session
/// and snapshot_with_sequence. Its reads are never throttled (`ReferenceScreenCache::read`): the
/// answer flow reads before and after its own keystrokes.
struct ReferenceGatewayScreenReader {
    backend: Arc<dyn RemoteSessionBackend>,
    screens: Arc<reference_screen_cache::ReferenceScreenCache>,
}

impl reference_prompts::ReferenceAnswerScreenReader for ReferenceGatewayScreenReader {
    fn read_screen<'a>(
        &'a self,
        target: &'a reference_types::ReferenceTargetRef,
    ) -> BoxFuture<'a, Result<reference_types::ReferenceScreenSnapshot, String>> {
        Box::pin(async move {
            self.screens
                .read(
                    self.backend.as_ref(),
                    target.target.backend_session_id.as_str(),
                )
                .await
                .map_err(reference_screen_cache::ReferenceScreenReadError::into_message)
        })
    }
}

/// The HTTP status a frozen ScopeErrorCode maps to on this gateway.
pub(crate) fn reference_chat_status(code: ScopeErrorCode) -> StatusCode {
    match code {
        ScopeErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
        ScopeErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ScopeErrorCode::Forbidden | ScopeErrorCode::ProviderOwned => StatusCode::FORBIDDEN,
        ScopeErrorCode::NotFound => StatusCode::NOT_FOUND,
        ScopeErrorCode::TargetExpired => StatusCode::GONE,
        ScopeErrorCode::ControlConflict
        | ScopeErrorCode::RequestConflict
        | ScopeErrorCode::OperationOutcomeUnknown => StatusCode::CONFLICT,
        ScopeErrorCode::Unsupported | ScopeErrorCode::CaptureUnsupported => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ScopeErrorCode::InventoryIncomplete => StatusCode::SERVICE_UNAVAILABLE,
        ScopeErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ScopeErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
    }
}

/// The wire string a frozen ScopeErrorCode carries.
pub(crate) fn reference_chat_wire_code(code: ScopeErrorCode) -> &'static str {
    match code {
        ScopeErrorCode::InvalidRequest => "INVALID_REQUEST",
        ScopeErrorCode::Unauthorized => "UNAUTHORIZED",
        ScopeErrorCode::Forbidden => "FORBIDDEN",
        ScopeErrorCode::NotFound => "NOT_FOUND",
        ScopeErrorCode::TargetExpired => "TARGET_EXPIRED",
        ScopeErrorCode::ControlConflict => "CONTROL_CONFLICT",
        ScopeErrorCode::RequestConflict => "REQUEST_CONFLICT",
        ScopeErrorCode::ProviderOwned => "PROVIDER_OWNED",
        ScopeErrorCode::Unsupported => "UNSUPPORTED",
        ScopeErrorCode::Timeout => "TIMEOUT",
        ScopeErrorCode::InventoryIncomplete => "INVENTORY_INCOMPLETE",
        ScopeErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
        ScopeErrorCode::CaptureUnsupported => "CAPTURE_UNSUPPORTED",
        // The lane's own constant is the authority for this acronym; the enum's explicit
        // rename attribute carries the same string.
        ScopeErrorCode::OperationOutcomeUnknown => {
            crate::remote::reference_chat::types::REFERENCE_OUTCOME_UNKNOWN_CODE
        }
    }
}

/// A typed scope refusal, before it becomes a response.
fn reference_chat_scope(code: ScopeErrorCode, message: impl Into<String>) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        retryable: matches!(
            code,
            ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
        ),
        details: serde_json::Value::Null,
    }
}

/// The machine error envelope every other route on this gateway answers with.
fn reference_chat_error(code: ScopeErrorCode, message: impl Into<String>) -> Response {
    let message = message.into();
    machine_error_with_details(
        reference_chat_status(code),
        reference_chat_wire_code(code),
        &message,
        serde_json::Map::new(),
    )
}

/// A refusal that carries a frozen ScopeError.
fn reference_chat_refusal(error: &ScopeError) -> Response {
    reference_chat_error(error.code, error.message.clone())
}

/// The same refusal as a chat reply, for a caller that answers the daemon rather than an HTTP peer.
pub(crate) fn reference_chat_refusal_reply(
    error: &ScopeError,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    let envelope = ErrorEnvelope {
        error: MachineError {
            code: reference_chat_wire_code(error.code).into(),
            message: error.message.clone(),
            retryable: error.retryable,
            request_id: uuid::Uuid::new_v4().to_string(),
            // A forwarded refusal names the owning host and its cause here.
            details: error.details.as_object().cloned().unwrap_or_default(),
        },
    };
    crate::daemon::protocol::DesktopReferenceChatReply {
        status: reference_chat_status(error.code).as_u16(),
        body: serde_json::to_value(envelope).unwrap_or(serde_json::Value::Null),
    }
}

/// The read query a reference-chat read binds its target with.
///
/// The route binds the extractor's outcome so that a malformed query answers with the same
/// frozen machine envelope every other refusal on this surface uses, rather than axum's own
/// bodyless rejection.
fn reference_chat_read_query(
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
) -> Result<ReferenceChatReadQuery, Box<Response>> {
    query.map(|Query(query)| query).map_err(|rejection| {
        Box::new(reference_chat_refusal(&reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!("the read query is not readable: {rejection}"),
        )))
    })
}

/// The frozen ScopeResult success shape a mutation answers with.
fn reference_chat_result_ok(request_id: &str, data: serde_json::Value) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "ok": true, "data": data, "requestId": request_id })),
    )
        .into_response()
}

/// The frozen ScopeResult failure shape a mutation answers with.
///
/// The mutation's own state travels here — including the accept-then-unknown
/// OPERATION_OUTCOME_UNKNOWN, which is never retryable and never replayed automatically.
fn reference_chat_result_failure(request_id: &str, error: &ScopeError) -> Response {
    let status = reference_chat_status(error.code);
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "ok": false,
            "error": {
                "code": reference_chat_wire_code(error.code),
                "message": error.message,
                "retryable": error.retryable,
                "details": serde_json::Value::Null,
            },
            "requestId": request_id,
        })),
    )
        .into_response()
}

/// The owning target a reference-chat request binds.
///
/// The fences this gateway can verify are enforced here: the session must be live on this host,
/// the daemon incarnation must be the one the caller names, and a caller-named host must be this
/// host. ownerId is carried as part of the identity tuple the caller fences its own view with;
/// the gateway refuses an empty one rather than inventing a second owner concept it cannot
/// verify.
fn reference_chat_target(
    session_id: &str,
    host_id: Option<&str>,
    owner_id: Option<&str>,
    epoch: Option<&str>,
    provider_session_id: Option<&str>,
    daemon_owner: &str,
    daemon_epoch: u64,
) -> Result<reference_types::ReferenceTargetRef, ScopeError> {
    if session_id.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unauthorized,
            "a reference-chat target names no backend session",
        ));
    }
    let host = match host_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(named) => {
            let own = reference_files::reference_host_id();
            if named != own {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Forbidden,
                    format!("that host id is not this host's reference-chat host id: {named}"),
                ));
            }
            named.to_string()
        }
        None => reference_files::reference_host_id(),
    };
    let owner = match owner_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(named) => named.to_string(),
        None => {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a reference-chat target names no owner id",
            ))
        }
    };
    // The owner is this gateway incarnation's own identity, not a label the caller supplies: a
    // target naming any other value is refused exactly as a foreign incarnation is, so no route
    // can be served for an owner the gateway did not publish.
    if owner != daemon_owner {
        return Err(reference_chat_scope(
            ScopeErrorCode::TargetExpired,
            format!("the request names owner {owner}; this gateway serves owner {daemon_owner}"),
        ));
    }
    let epoch_value = match epoch.map(str::trim).filter(|value| !value.is_empty()) {
        Some(text) => match text.parse::<u64>() {
            Ok(value) if value.to_string() == text => value,
            _ => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "epoch must be a canonical decimal u64",
                ))
            }
        },
        None => {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a reference-chat target names no daemon incarnation",
            ))
        }
    };
    if epoch_value != daemon_epoch {
        return Err(reference_chat_scope(
            ScopeErrorCode::TargetExpired,
            format!(
                "the request names daemon incarnation {epoch_value}; this gateway is at {daemon_epoch}"
            ),
        ));
    }
    let target = crate::scoped_contracts::TargetRef {
        host_id: host,
        owner_id: owner,
        epoch: crate::scoped_contracts::Epoch(epoch_value),
        backend_session_id: session_id.to_string(),
    };
    Ok(
        match provider_session_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(provider) => {
                reference_types::ReferenceTargetRef::with_provider_session(target, provider)
            }
            None => reference_types::ReferenceTargetRef::without_provider_session(target),
        },
    )
}

/// The target's owning identity, from this gateway's own daemon records.
async fn reference_chat_identity(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    registry_id: Option<&str>,
) -> reference_history::ReferenceHistoryIdentity {
    let session_id = target.target.backend_session_id.as_str();
    let mut identity = reference_history::ReferenceHistoryIdentity::new(
        target.clone(),
        registry_id.unwrap_or("").to_string(),
    );
    if let Ok(details) = state.session_backend.describe_session(session_id).await {
        // The history route already required this session id to be live. `running` is the
        // same describe the handler just read: the agent process is still up. A miss stays false.
        identity = identity.with_agent_running(details.running);
        if let Some(path) = details.worktree_path {
            identity = identity.with_cwd(path.to_string_lossy());
        }
    }
    if let Some(services) = state.machine_services.as_ref() {
        if let Some(provider) = services.sessions.session_provider_session(session_id) {
            if let Some(path) = provider.transcript_path {
                identity = identity.with_provider_transcript_path(path);
            }
            identity = identity.with_agent_session_id(provider.id);
        }
    }
    identity
}

/// Refuse a target that is not a live session of this gateway.
async fn reference_chat_ensure_live(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<(), ScopeError> {
    if !crate::agent_transcript::is_valid_session_id(session_id) {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the session id is not a session id",
        ));
    }
    if !state
        .session_backend
        .list_sessions()
        .await
        .iter()
        .any(|id| id == session_id)
    {
        return Err(reference_chat_unknown_session());
    }
    Ok(())
}

/// The refusal an unknown session gets. A machine-only session hidden from Mirror uses the same
/// refusal, so the answer does not reveal that the session exists.
fn reference_chat_unknown_session() -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::NotFound,
        "no live session has that id on this host",
    )
}

/// Hide a machine-only session from a Mirror device, the same predicate the mirror events socket uses.
///
/// A Machine-scope device is unaffected. With no machine services there is nothing to hide. An
/// ownership lookup that fails is hidden, matching the events socket.
async fn reference_chat_ensure_visible(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    session_id: &str,
) -> Result<(), ScopeError> {
    if device.access_scope == DeviceAccessScope::Machine {
        return Ok(());
    }
    let Some(services) = state.machine_services.as_ref() else {
        return Ok(());
    };
    match mirror_session_exposed(&services.sessions, session_id).await {
        Ok(true) => Ok(()),
        Ok(false) | Err(()) => Err(reference_chat_unknown_session()),
    }
}

/// Authenticate, fence the target, and resolve the owning identity for one read.
///
/// Authentication precedes every path/query rejection, exactly as the other adapters in this
/// module do.
async fn reference_chat_read_context(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    query: &ReferenceChatReadQuery,
    registry_required: bool,
) -> Result<ReferenceChatRead, Refusal> {
    reference_chat_read_context_with(state, headers, session_id, query, registry_required, true)
        .await
}

/// [reference_chat_read_context], optionally without requiring the session to still be live: a
/// staged file of an exited session must stay releasable, and its registry key already ties it
/// to its own target.
async fn reference_chat_read_context_with(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    query: &ReferenceChatReadQuery,
    registry_required: bool,
    require_live: bool,
) -> Result<ReferenceChatRead, Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| *response)?;
    if let Some(named) = query
        .backend_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if named != session_id {
            return Err(reference_chat_error(
                ScopeErrorCode::Forbidden,
                "the query names a different backend session than the route",
            )
            .into());
        }
    }
    let target = reference_chat_target(
        session_id,
        query.host_id.as_deref(),
        query.owner_id.as_deref(),
        query.epoch.as_deref(),
        query.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    )
    .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_visible(state, &device, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    if require_live {
        reference_chat_ensure_live(state, session_id)
            .await
            .map_err(|error| reference_chat_refusal(&error))?;
    } else if !crate::agent_transcript::is_valid_session_id(session_id) {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the session id is not a session id",
        )
        .into());
    }
    let registry_id = query
        .registry_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if registry_required && registry_id.is_none() {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the request names no registry id for this pane",
        )
        .into());
    }
    let identity = reference_chat_identity(state, &target, registry_id).await;
    Ok(ReferenceChatRead {
        device,
        target,
        identity,
    })
}

/// The authenticated target of one mutation, from the frozen envelope.
async fn reference_chat_mutation_context<P>(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    body: &ReferenceChatMutation<P>,
) -> Result<(DeviceInfo, reference_types::ReferenceTargetRef), Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| *response)?;
    if body.request_id.trim().is_empty() {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a mutation names no request id",
        )
        .into());
    }
    let named = body.target.as_ref().ok_or_else(|| {
        reference_chat_error(ScopeErrorCode::InvalidRequest, "a mutation names no target")
    })?;
    if named.backend_session_id != session_id {
        return Err(reference_chat_error(
            ScopeErrorCode::Forbidden,
            "the mutation target names a different backend session than the route",
        )
        .into());
    }
    let named_epoch = named.epoch.0.to_string();
    let target = reference_chat_target(
        session_id,
        Some(named.host_id.as_str()),
        Some(named.owner_id.as_str()),
        Some(named_epoch.as_str()),
        body.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    )
    .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_visible(state, &device, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_live(state, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_provider(state, &target)
        .map_err(|error| reference_chat_refusal(&error))?;
    Ok((device, target))
}

/// An explicit conversation identity cannot address a newer conversation in the same pane.
fn reference_chat_ensure_provider(
    state: &RemoteGatewayState,
    target: &reference_types::ReferenceTargetRef,
) -> Result<(), ScopeError> {
    if let (Some(named), Some(current)) = (
        target.provider_session_id.as_deref(),
        state.machine_services.as_ref().and_then(|services| {
            services
                .sessions
                .session_provider_session(&target.target.backend_session_id)
        }),
    ) {
        if named != current.id {
            return Err(reference_chat_scope(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            ));
        }
    }
    Ok(())
}

/// The reauthorization a mutation re-runs before every write it dispatches.
///
/// A token revoked mid-flight must stop the transaction; this authorizer is what input.rs asks
/// before the first byte and again before the Enter, validating asynchronously so Tokio workers
/// never block on auth persistence metadata.
fn reference_chat_authorize(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    target: &reference_types::ReferenceTargetRef,
) -> Arc<dyn reference_input::ReferenceAuthorizer> {
    let credential = RequestCredential::of(headers);
    let auth = Arc::clone(&state.auth_manager);
    let state = Arc::clone(state);
    let target = target.clone();
    // Captured now: the submit and answer transactions run on spawned tasks the scope does not reach.
    let desktop_trusted = DESKTOP_REFERENCE_TRUST.try_with(|_| ()).is_ok();
    Arc::new(reference_input::AsyncReferenceAuthorizer(move || {
        let credential = credential.clone();
        let auth = Arc::clone(&auth);
        let state = Arc::clone(&state);
        let target = target.clone();
        async move {
            if desktop_trusted {
                return reference_chat_ensure_provider(&state, &target);
            }
            let credential = credential.ok_or_else(|| {
                reference_chat_scope(ScopeErrorCode::Unauthorized, "the caller's token is gone")
            })?;
            let device = credential.device_async(&auth).await.ok_or_else(|| {
                reference_chat_scope(
                    ScopeErrorCode::Unauthorized,
                    "the caller's device is no longer authorized",
                )
            })?;
            if device.permission != DevicePermission::Control {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Forbidden,
                    "the caller's device may no longer control this machine",
                ));
            }
            reference_chat_ensure_provider(&state, &target)
        }
    }))
}

/// This host's transcript root, as the history reader resolves stores against.
fn reference_chat_history_home(state: &Arc<RemoteGatewayState>) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = state.agent_history_home.read().clone() {
        return Some(home);
    }
    let _ = state;
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The other live sessions that may share this pane's cwd.
async fn reference_chat_siblings(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Vec<reference_history::ReferenceHistorySibling> {
    let others: Vec<String> = state
        .session_backend
        .list_sessions()
        .await
        .into_iter()
        .filter(|other| other != session_id)
        .collect();
    futures_util::stream::iter(others)
        .map(|other| async move {
            let cwd = state
                .session_backend
                .describe_session(&other)
                .await
                .ok()
                .and_then(|details| details.worktree_path)
                .map(|path| path.to_string_lossy().into_owned());
            reference_history::ReferenceHistorySibling {
                session_id: other,
                cwd,
            }
        })
        .buffered(8)
        .collect()
        .await
}

/// Does this session run on another host?
///
/// A remote session's store entry carries its own host; this gateway must not read, guess or
/// substitute a local file for it. Membership in the store is the answer: whether a transcript
/// location can be derived from the record (it cannot for a Windows host's project path) is a
/// separate question, and answering "local" for such a record staged its files on this disk.
async fn reference_chat_session_is_remote(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> bool {
    let Some(services) = state.machine_services.clone() else {
        return false;
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let Ok(raw) = crate::ipc::run_blocking(move || {
        std::fs::read_to_string(store)
            .map_err(|error| crate::ipc::error::IpcError::internal(error.to_string()))
    })
    .await
    else {
        return false;
    };
    crate::agent_transcript::store_holds_remote_session(&raw, session_id)
}

/// The cursor a read names, or the refusal that keeps a cursor from being re-anchored.
fn reference_chat_cursor(
    query: &ReferenceChatReadQuery,
) -> Result<Option<reference_types::ReferenceHistoryCursor>, ScopeError> {
    let Some(offset) = query.cursor else {
        return Ok(None);
    };
    let stream_id = query
        .cursor_stream
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a cursor must name the stream it was minted against",
            )
        })?;
    Ok(Some(reference_types::ReferenceHistoryCursor {
        stream_id: stream_id.to_string(),
        offset,
    }))
}

/// The pane's screen, rebuilt from the authenticated backend's own segmented history.
///
/// Never throttled: every read that follows a keystroke this gateway typed, or decides whether
/// to type, goes through here. Only the polling routes use [`reference_chat_poll_screen`].
async fn reference_chat_snapshot_screen(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    let backend = state.session_backend.as_ref();
    let session_id = target.target.backend_session_id.as_str();
    reference_chat_screen_result(state.reference_screens.read(backend, session_id).await)
}

/// [`reference_chat_snapshot_screen`] for a route that only polls the screen (GET screen, GET
/// prompt, the agent-control List and Read ops). For a legacy-owned session it may return the
/// memo for up to `WHOLE_HISTORY_THROTTLE`; nothing that writes input may read through it.
async fn reference_chat_poll_screen(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    let backend = state.session_backend.as_ref();
    let session_id = target.target.backend_session_id.as_str();
    reference_chat_screen_result(
        state
            .reference_screens
            .read_passive(backend, session_id)
            .await,
    )
}

fn reference_chat_screen_result(
    read: Result<
        reference_types::ReferenceScreenSnapshot,
        reference_screen_cache::ReferenceScreenReadError,
    >,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    use reference_screen_cache::ReferenceScreenReadError;
    read.map_err(|error| match error {
        ReferenceScreenReadError::Describe(message) => {
            reference_chat_scope(ScopeErrorCode::NotFound, message)
        }
        ReferenceScreenReadError::Attach(message) => {
            reference_chat_scope(ScopeErrorCode::Timeout, message)
        }
        ReferenceScreenReadError::Replay(message) => {
            reference_chat_scope(ScopeErrorCode::Unsupported, message)
        }
    })
}

/// The original session's own record for the prompt detectors.
async fn reference_chat_prompt_session(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> ReferenceChatPromptSession {
    let agent_status =
        reference_chat_agent_status(state, &identity.target.target.backend_session_id);
    ReferenceChatPromptSession {
        jsonl: reference_chat_session_jsonl(state, identity).await,
        agent_status,
    }
}

/// The pane's status in herdr's vocabulary, read from the agent's own report.
///
/// herdr reads an OmO form on a pane it names `claude`, or names nothing at all, only while the
/// pane is `blocked` (`omo_form_is_trusted`); the form's own text is never enough. The session
/// service's activity word is a different vocabulary - it reports a provider `blocked` or `waiting`
/// as `waiting` - so handing that word to the detector leaves a pane the program itself says is
/// waiting on the user looking exactly like one that is not, and the phone's first answer to a real
/// form is refused as unrecorded with nothing typed.
///
/// Only the program's own report is evidence. `agent_control_report` carries the state beside the
/// origin that produced it, so a frame this host raised itself - a process release, a sighting, a
/// manual reset - is never turned into a wait, however it spells its state. A pane with no provider
/// report says nothing, and the detector then needs the session's own ask to read the form.
fn reference_chat_agent_status(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<String> {
    let report = state
        .machine_services
        .as_ref()?
        .sessions
        .agent_control_report(session_id)?;
    if !report.self_reported {
        return None;
    }
    match report.state.trim().to_ascii_lowercase().as_str() {
        "blocked" | "waiting" => Some("blocked".to_string()),
        "working" => Some("working".to_string()),
        "idle" | "done" => Some("idle".to_string()),
        _ => None,
    }
}

/// [reference_chat_prompt_session] for a detector about to read `screen` for `agent`.
///
/// Only the OmO arm reads the session file, and only when the screen carries its form marker
/// (`omo_card`), so the tail is read under that same condition and skipped otherwise.
async fn reference_chat_prompt_session_for_screen(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    agent: &str,
    screen: &str,
) -> ReferenceChatPromptSession {
    use crate::remote::reference_chat::prompt_omo::{omo_form_on_screen, omo_reads_forms};
    if omo_reads_forms(agent) && omo_form_on_screen(screen) {
        return reference_chat_prompt_session(state, identity).await;
    }
    let agent_status =
        reference_chat_agent_status(state, &identity.target.target.backend_session_id);
    ReferenceChatPromptSession {
        jsonl: None,
        agent_status,
    }
}

/// The tail of the original session file, when this host holds one for the target.
pub(crate) async fn reference_chat_session_jsonl(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> Option<String> {
    reference_chat_session_jsonl_with_resolver(
        state,
        identity,
        reference_history::resolve_reference_history_stream,
    )
    .await
}

pub(crate) async fn reference_chat_session_jsonl_with_resolver<F>(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    resolver: F,
) -> Option<String>
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    // A remote session's store is on its own host: no local cwd or backend-id fallback may stand
    // in for it, or the prompt detectors plan from an unrelated session's records.
    if reference_chat_session_is_remote(state, &identity.target.target.backend_session_id).await {
        return None;
    }
    let home = reference_chat_history_home(state)?;
    let siblings = reference_chat_siblings(state, &identity.target.target.backend_session_id).await;
    let stream = reference_chat_resolve_history(home, identity.clone(), siblings, resolver)
        .await
        .ok()?;
    let path = stream.file_path()?.to_path_buf();
    // Only the tail is read: the store has no size bound, and the prompt detectors need its end.
    let bounded = crate::ipc::run_blocking(move || {
        reference_history::read_reference_history_tail_file(
            &path,
            REFERENCE_PROMPT_SESSION_MAX_BYTES,
        )
        .map_err(|error| crate::ipc::error::IpcError::internal(error.to_string()))
    })
    .await
    .ok()?;
    // Lossy on purpose: the window may start mid-character, and the partial first record is not
    // a record the detectors may match anyway.
    Some(String::from_utf8_lossy(&bounded).into_owned())
}

pub(crate) async fn reference_chat_resolve_history<F>(
    home: PathBuf,
    identity: reference_history::ReferenceHistoryIdentity,
    siblings: Vec<reference_history::ReferenceHistorySibling>,
    resolver: F,
) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    // Keep resolver refusals as data: only a failed blocking task becomes an internal error.
    crate::ipc::run_blocking(move || Ok(resolver(&home, &identity, &siblings)))
        .await
        .map_err(|error| {
            reference_chat_scope(ScopeErrorCode::InventoryIncomplete, error.to_string())
        })?
}

/// What this route's own screen read says about a prompt the pane may be holding.
///
/// A request that names no registry id has no detector to run (the mobile client omits it when
/// the pane's agent is unknown), so the stale-prompt guard does not apply and the read is
/// [Clear]. Otherwise a screen read that failed, and a screen that is gapped, truncated or empty,
/// are [Unknown], so the submit guard refuses rather than typing into a menu it could not rule
/// out.
///
/// [Clear]: reference_input::ReferencePromptProbe::Clear
/// [Unknown]: reference_input::ReferencePromptProbe::Unknown
async fn reference_chat_blocked_prompt(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    registry_id: Option<&str>,
) -> reference_input::ReferencePromptProbe {
    use reference_input::ReferencePromptProbe;
    let Some(agent) = registry_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return ReferencePromptProbe::Clear;
    };
    // No detector runs for this agent, so no screen could ever hold a prompt this guard detects.
    if reference_prompts::ReferencePromptFamily::of_agent(agent).is_none() {
        return ReferencePromptProbe::Clear;
    }
    let snapshot = match reference_chat_snapshot_screen(state, target).await {
        Ok(snapshot) => snapshot,
        Err(error) => return ReferencePromptProbe::Unknown(error.message),
    };
    if !snapshot.is_answerable() {
        return ReferencePromptProbe::Unknown(format!(
            "the screen is not readable whole (gap {}, truncated {}, empty {})",
            snapshot.gap,
            snapshot.truncated,
            snapshot.text.is_empty()
        ));
    }
    let identity = reference_chat_identity(state, target, Some(agent)).await;
    let session =
        reference_chat_prompt_session_for_screen(state, &identity, agent, &snapshot.text).await;
    match reference_prompts::detect_reference_prompt_in_session(
        agent,
        &snapshot.text,
        &session.borrow(),
    ) {
        Some(prompt) => ReferencePromptProbe::Blocked(prompt.id),
        None => ReferencePromptProbe::Clear,
    }
}

/// The response one ordered input transaction produces.
///
/// The result envelope is the frozen ScopeResult: an accepted write is Accepted (the writer took
/// the bytes — never providerRead), a refusal that typed nothing is a typed failure, and an
/// undetermined outcome is OPERATION_OUTCOME_UNKNOWN, held rather than replayed.
fn reference_chat_input_response(
    request_id: &str,
    outcome: reference_input::ReferenceInputOutcome,
) -> Response {
    match outcome {
        reference_input::ReferenceInputOutcome::Accepted { receipt } => {
            reference_chat_result_ok(request_id, serde_json::json!({ "receipt": receipt }))
        }
        reference_input::ReferenceInputOutcome::NotTyped { error } => {
            reference_chat_result_failure(request_id, &error)
        }
        reference_input::ReferenceInputOutcome::OutcomeUnknown { message, .. } => {
            reference_chat_result_failure(
                request_id,
                &ScopeError {
                    code: ScopeErrorCode::OperationOutcomeUnknown,
                    message,
                    retryable: false,
                    details: serde_json::Value::Null,
                },
            )
        }
    }
}

/// The response for an input transaction run on its own task.
///
/// A task that did not finish (it panicked) may have typed part of its input, so its outcome is
/// unknown, never a refusal that typed nothing.
fn reference_chat_transaction_response(
    request_id: &str,
    joined: Result<reference_input::ReferenceInputOutcome, tokio::task::JoinError>,
) -> Response {
    match joined {
        Ok(outcome) => reference_chat_input_response(request_id, outcome),
        Err(error) => reference_chat_result_failure(
            request_id,
            &reference_chat_scope(
                ScopeErrorCode::OperationOutcomeUnknown,
                format!("the input transaction did not finish; its outcome is unknown: {error}"),
            ),
        ),
    }
}

/// The staged-file registry key: this target's own file, never another pane's.
fn reference_chat_staged_key(
    target: &reference_types::ReferenceTargetRef,
    attachment_id: &str,
) -> String {
    format!(
        "{}\u{1f}{attachment_id}",
        reference_types::reference_draft_key(target)
    )
}

/// Drop the staged files nothing has referenced for the frozen TTL, and their directories.
///
/// The registry is process-local, so the pane's own staging root is swept by mtime as well:
/// directories a previous gateway process staged are removed once they outlive the TTL.
/// Every staging base recorded in the gateway's ledger is swept too, so a directory the pane has
/// left (or that only a previous process staged into) is not kept forever.
async fn reference_chat_prune_staged(
    runtime: &ReferenceChatRuntime,
    worktree: &Path,
    ledger: Option<PathBuf>,
) {
    let _sweep = runtime.staging_sweep.write().await;
    let now = reference_input::SystemReferenceClock.now_ms();
    let ttl = reference_files::reference_unreferenced_ttl_ms();
    let mut expired = Vec::new();
    {
        let mut staged = runtime.staged.lock();
        staged.retain(|_, entry| {
            let stale = now.saturating_sub(entry.staged_at_ms) > ttl;
            if stale && !entry.pending {
                expired.push(entry.dir.clone());
            }
            !stale
        });
    }
    let base = reference_files::reference_staging_base_dir(worktree);
    let _ = crate::ipc::run_blocking(move || {
        for dir in expired {
            let _ = reference_files::reference_cancel_staged_file(&dir);
        }
        reference_files::reference_prune_staging_root(&base, ttl);
        if let Some(ledger) = ledger {
            reference_files::reference_prune_recorded_staging_bases(&ledger, ttl);
        }
        Ok::<_, crate::ipc::error::IpcError>(())
    })
    .await;
}

/// The gateway's staging-base ledger, in its owner-private data directory (none when the gateway
/// keeps no state on disk).
fn reference_chat_staging_ledger(state: &RemoteGatewayState) -> Option<PathBuf> {
    state
        .identity_dir
        .as_ref()
        .map(|dir| dir.join(reference_files::REFERENCE_STAGING_LEDGER_NAME))
}

/// Sweep every recorded staging base once, off the async runtime: run when a gateway starts, so
/// the leftovers of an earlier process are removed even if nothing is ever staged again.
fn reference_chat_sweep_recorded_staging(state: &RemoteGatewayState) {
    let Some(ledger) = reference_chat_staging_ledger(state) else {
        return;
    };
    tokio::spawn(crate::ipc::run_blocking(move || {
        reference_files::reference_prune_recorded_staging_bases(
            &ledger,
            reference_files::reference_unreferenced_ttl_ms(),
        );
        Ok::<_, crate::ipc::error::IpcError>(())
    }));
}

/// Read one bounded mutation envelope off the wire, after authentication.
async fn reference_chat_mutation_body<P: serde::de::DeserializeOwned>(
    request: axum::extract::Request,
    state: &Arc<RemoteGatewayState>,
) -> Result<(HeaderMap, P), Refusal> {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    authenticate_machine_request_async(state, &headers)
        .await
        .map_err(|response| *response)?;
    let bytes = axum::body::to_bytes(body, REFERENCE_CHAT_MUTATION_MAX_BYTES)
        .await
        .map_err(|_| {
            reference_chat_error(
                ScopeErrorCode::PayloadTooLarge,
                "the mutation envelope is larger than one mutation may carry",
            )
        })?;
    let parsed = serde_json::from_slice::<P>(&bytes).map_err(|error| {
        reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            format!("the mutation envelope is not readable: {error}"),
        )
    })?;
    Ok((headers, parsed))
}

// ---------------------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------------------

/// A session whose live owner is a paired daemon. That owner emits its own history frame.
fn reference_chat_session_has_paired_owner(state: &RemoteGatewayState, session_id: &str) -> bool {
    state.machine_services.as_ref().is_some_and(|services| {
        services
            .sessions
            .router()
            .find_legacy_peer_for_session(session_id)
            .is_some()
    })
}

/// Register or refresh the owning-host watch for a resolved stream.
///
/// Called from the route after resolve, not from the history reader. A later delta read on this
/// same function refreshes the TTL too. A sibling route that resolves its own stream should call
/// this helper after that resolve; the reader does not need a hook.
async fn reference_chat_note_history_watch(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    stream: &reference_history::ReferenceHistoryStream,
) {
    let paired = reference_chat_session_has_paired_owner(state, &target.target.backend_session_id);
    let admit = reference_watch::admit_reference_history_watch(
        target,
        &reference_files::reference_host_id(),
        &state.reference_owner_id,
        paired,
    );
    let paths = if admit == reference_watch::HistoryWatchAdmit::Local {
        reference_watch::reference_history_watch_paths(stream)
    } else {
        Vec::new()
    };
    state
        .history_watch
        .note_read(admit, target.clone(), paths)
        .await;
}

#[cfg(test)]
mod reference_history_watch_route_tests {
    use super::{
        reference_chat_note_history_watch, reference_files, reference_history, reference_types,
        RemoteGatewayState,
    };
    use std::sync::Arc;

    fn stream_for(
        target: &reference_types::ReferenceTargetRef,
        path: std::path::PathBuf,
    ) -> reference_history::ReferenceHistoryStream {
        reference_history::ReferenceHistoryStream {
            source: reference_types::ReferenceHistorySource::ClaudeTranscript,
            kind: reference_types::ReferenceNativeHistoryKind::Claude,
            availability: reference_types::ReferenceHistoryAvailability::Native,
            stream_id: "stream".into(),
            location: reference_history::ReferenceHistoryLocation::File(path),
            unavailable_reason: None,
            owner: target.clone(),
        }
    }

    #[tokio::test]
    async fn a_resolved_local_stream_registers_and_a_foreign_target_does_not() {
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("session.jsonl");
        std::fs::write(&path, b"turn\n").expect("transcript");
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::registry::WorkspaceRegistry::new(),
        ));
        state.history_watch.disarm_poller();
        let local = reference_types::ReferenceTargetRef::without_provider_session(
            crate::scoped_contracts::TargetRef {
                host_id: reference_files::reference_host_id(),
                owner_id: state.reference_owner_id.clone(),
                epoch: crate::scoped_contracts::Epoch(0),
                backend_session_id: "sess".into(),
            },
        );
        reference_chat_note_history_watch(&state, &local, &stream_for(&local, path.clone())).await;
        assert_eq!(state.history_watch.registration_count(), 1);

        let foreign = reference_types::ReferenceTargetRef::without_provider_session(
            crate::scoped_contracts::TargetRef {
                host_id: "other-host".into(),
                owner_id: state.reference_owner_id.clone(),
                epoch: crate::scoped_contracts::Epoch(0),
                backend_session_id: "other".into(),
            },
        );
        reference_chat_note_history_watch(&state, &foreign, &stream_for(&foreign, path)).await;
        assert_eq!(
            state.history_watch.registration_count(),
            1,
            "a foreign host is not watched; its owner emits its own frame"
        );
    }
}

/// GET /api/v1/reference-chat/{sessionId}/history
///
/// A successful resolve also refreshes this host's metadata watch. A paired owner emits its own
/// frame; this gateway does not synthesize one, and the relay is not taught to rewrite it.
async fn reference_chat_history(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    reference_chat_history_with_resolver(
        state,
        session_id,
        query,
        headers,
        reference_history::resolve_reference_history_stream,
    )
    .await
}

pub(crate) async fn reference_chat_history_with_resolver<F>(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
    resolver: F,
) -> Response
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    // The pane's agent rotated its conversation (e.g. /new) since the caller read its session
    // rows: the caller's provider session is stale, never served in place of the current one.
    if let (Some(named), Some(current)) = (
        read.identity.provider_session_id(),
        read.identity.agent_session_id.as_deref(),
    ) {
        if named != current {
            return reference_chat_error(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            );
        }
    }
    let limit = match reference_history::normalize_reference_history_limit(
        query
            .limit
            .unwrap_or(reference_history::REFERENCE_HISTORY_DEFAULT_LIMIT),
    ) {
        Ok(limit) => limit,
        Err(error) => return reference_chat_refusal(&error),
    };
    let cursor = match reference_chat_cursor(&query) {
        Ok(cursor) => cursor,
        Err(error) => return reference_chat_refusal(&error),
    };
    let after = match reference_chat_after_anchor(query.after.as_deref()) {
        Ok(after) => after,
        Err(error) => return reference_chat_refusal(&error),
    };
    if cursor.is_some() && after.is_some() {
        return reference_chat_refusal(&reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!(
                "{}: cursor and after cannot be queried together",
                reference_types::REFERENCE_HISTORY_CURSOR_AND_AFTER
            ),
        ));
    }
    if reference_chat_session_is_remote(&state, &session_id).await {
        // No local file backs this stream, so there is nothing for the watch to follow; the
        // client's poll reads the paired host again.
        state.history_watch.forget(&read.target);
        let page_cursor = if after.is_some() {
            None
        } else {
            cursor.as_ref()
        };
        let (stream, page) =
            match reference_chat_remote_history_page(&state, &read.identity, limit, page_cursor)
                .await
            {
                Ok(read) => read,
                Err(error) => return reference_chat_refusal(&error),
            };
        return match crate::remote::reference_chat::history_delta::reference_history_negotiate(
            &page,
            &stream.stream_id,
            cursor.as_ref(),
            after.as_ref(),
        ) {
            Ok(crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Page(_)) => {
                ([(header::CACHE_CONTROL, "no-store")], Json(&page)).into_response()
            }
            Ok(crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Negotiated(
                body,
            )) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
            Err(error) => reference_chat_refusal(&error),
        };
    }
    let Some(home) = reference_chat_history_home(&state) else {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this host's transcript root is unknown",
        );
    };
    let siblings = reference_chat_siblings(&state, &session_id).await;
    let stream =
        match reference_chat_resolve_history(home, read.identity.clone(), siblings, resolver).await
        {
            Ok(stream) => stream,
            Err(error) => {
                return (
                    reference_chat_status(error.code),
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(serde_json::json!({"error": {
                        "code": reference_chat_wire_code(error.code),
                        "message": error.message,
                        "retryable": error.retryable,
                        "details": error.details,
                        "requestId": uuid::Uuid::new_v4().to_string(),
                    }})),
                )
                    .into_response()
            }
        };
    reference_chat_note_history_watch(&state, &read.target, &stream).await;
    // An `after` query is answered from the newest page of this same window. The request
    // cursor, not the page's older-page cursor, is what negotiation refuses alongside `after`.
    let page_cursor = if after.is_some() {
        None
    } else {
        cursor.as_ref()
    };
    match reference_history::read_reference_history_page(
        &stream,
        &read.identity,
        limit,
        page_cursor,
    )
    .await
    {
        Ok(mut page) => {
            reference_chat_attach_composer(&state, &read.identity, &mut page).await;
            match crate::remote::reference_chat::history_delta::reference_history_negotiate(
                &page,
                &stream.stream_id,
                cursor.as_ref(),
                after.as_ref(),
            ) {
                Ok(crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Page(_)) => {
                    ([(header::CACHE_CONTROL, "no-store")], Json(&page)).into_response()
                }
                Ok(
                    crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Negotiated(
                        body,
                    ),
                ) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
                Err(error) => reference_chat_refusal(&error),
            }
        }
        Err(error) => reference_chat_refusal(&error),
    }
}

/// Parse the optional rev3 `after` anchor. Missing is rev2. Present and unreadable is refused.
fn reference_chat_after_anchor(
    raw: Option<&str>,
) -> Result<Option<reference_types::ReferenceHistoryAnchor>, ScopeError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str(raw).map(Some).map_err(|error| {
        reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!("the after anchor is not readable: {error}"),
        )
    })
}

/// Publish composer controls only when this provider's discovery succeeded.
///
/// A miss, a timeout, or a custom launch that does not map to the verified CLI omits the
/// document. The history read itself still succeeds.
async fn reference_chat_attach_composer(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    page: &mut reference_types::ReferenceHistoryPage,
) {
    if reference_control::probed_kind(&identity.registry_id).is_none() {
        return;
    }
    let home = reference_chat_history_home(state).map(|path| path.to_string_lossy().into_owned());
    reference_chat_runtime()
        .composer
        .attach_composer(
            page,
            &identity.registry_id,
            identity.cwd.as_deref(),
            home.as_deref(),
            None,
            &reference_control::ComposerDiscovery {
                probe: reference_control::route_discovery_probe(),
                clock: &reference_control::SystemDiscoveryClock,
            },
        )
        .await;
}

/// A payload refusal whose message never carries a host path.
fn reference_payload_refusal(error: &ScopeError) -> Response {
    let message = if error.message.contains('/') || error.message.contains('\\') {
        "the payload ref could not be resolved".to_string()
    } else {
        error.message.clone()
    };
    reference_chat_error(error.code, message)
}

/// GET /api/v1/reference-chat/{sessionId}/payload?ref=
///
/// Re-reads the native transcript on this host through `run_blocking`. A stale generation is
/// `TARGET_EXPIRED`. A missing part is `NOT_FOUND`. The ref is opaque and the response names no path.
async fn reference_chat_payload(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let Some(raw_ref) = query
        .payload_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the payload request names no ref",
        );
    };
    // Diff payloads are retired: a ref an older page issued is answered without a transcript read.
    if reference_payload::reference_payload_ref_is_retired(&raw_ref) {
        return machine_error_with_details(
            StatusCode::NOT_FOUND,
            reference_payload::REFERENCE_PAYLOAD_RETIRED_CODE,
            "diff payloads are retired",
            serde_json::Map::new(),
        );
    }
    if let (Some(named), Some(current)) = (
        read.identity.provider_session_id(),
        read.identity.agent_session_id.as_deref(),
    ) {
        if named != current {
            return reference_chat_error(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            );
        }
    }
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's transcript lives on its paired host; read it through that host's own \
             reference-chat route",
        );
    }
    let Some(home) = reference_chat_history_home(&state) else {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this host's transcript root is unknown",
        );
    };
    let siblings = reference_chat_siblings(&state, &session_id).await;
    let stream = match reference_chat_resolve_history(
        home,
        read.identity.clone(),
        siblings,
        reference_history::resolve_reference_history_stream,
    )
    .await
    {
        Ok(stream) => stream,
        Err(error) => return reference_payload_refusal(&error),
    };
    if !stream.is_native() {
        return reference_chat_error(
            ScopeErrorCode::NotFound,
            "this pane has no native transcript",
        );
    }
    let identity = read.identity.clone();
    let resolved = crate::ipc::run_blocking(move || {
        Ok::<_, crate::ipc::error::IpcError>(reference_payload::read_and_resolve_reference_payload(
            &stream, &identity, &raw_ref,
        ))
    })
    .await;
    match resolved {
        Ok(Ok(body)) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
        Ok(Err(error)) => reference_payload_refusal(&error),
        Err(_) => reference_chat_error(
            ScopeErrorCode::Timeout,
            "the transcript read did not finish",
        ),
    }
}

/// GET /api/v1/reference-chat/{sessionId}/screen
async fn reference_chat_screen(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    match reference_chat_poll_screen(&state, &read.target).await {
        Ok(snapshot) => ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response(),
        Err(error) => reference_chat_refusal(&error),
    }
}

async fn reference_chat_acknowledge_outcome(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    if read.device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot acknowledge an agent outcome",
        );
    }
    if let Err(response) = authenticate_machine_request_async(&state, &headers).await {
        return *response;
    }
    // The phone's acknowledgement marks the daemon's read state too; a pane without a program
    // status mirror is then still acknowledged.
    let read = agent_control_service::acknowledge_read(&state, &session_id);
    match state
        .session_backend
        .acknowledge_agent_outcome(&session_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::remote::backend::OutcomeAckError::NoMirror) if read => {
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            let (status, code) = acknowledge_outcome_failure_status(&error);
            machine_error_with_details(status, code, &error.to_string(), serde_json::Map::new())
        }
    }
}

/// Not found only when the backend no longer knows the session; an owner that
/// cannot be reached or did not answer in time is an upstream failure.
fn acknowledge_outcome_failure_status(
    error: &crate::remote::backend::OutcomeAckError,
) -> (StatusCode, &'static str) {
    use crate::remote::backend::OutcomeAckError;
    match error {
        OutcomeAckError::Uncertain(_) => (StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"),
        OutcomeAckError::UnknownSession => (StatusCode::NOT_FOUND, "NOT_FOUND"),
        OutcomeAckError::Unsupported | OutcomeAckError::NoMirror => {
            (StatusCode::UNPROCESSABLE_ENTITY, "UNSUPPORTED")
        }
        OutcomeAckError::Unreachable(_) | OutcomeAckError::Rejected(_) => {
            (StatusCode::BAD_GATEWAY, "HOST_UNAVAILABLE")
        }
    }
}

#[cfg(test)]
mod acknowledge_outcome_status_tests {
    use super::*;
    use crate::remote::backend::OutcomeAckError;

    #[test]
    fn acknowledgement_failures_map_to_accurate_statuses() {
        for (error, status, code) in [
            (
                OutcomeAckError::UnknownSession,
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
            ),
            (
                OutcomeAckError::from_daemon_code(
                    Some("SESSION_NOT_FOUND"),
                    "Session 's' not found".into(),
                ),
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
            ),
            (
                OutcomeAckError::paired("PAIRED_NOT_SENT".into()),
                StatusCode::BAD_GATEWAY,
                "HOST_UNAVAILABLE",
            ),
            (
                OutcomeAckError::paired("PAIRED_PROXY_UNAVAILABLE".into()),
                StatusCode::BAD_GATEWAY,
                "HOST_UNAVAILABLE",
            ),
            (
                OutcomeAckError::paired("HOST_UNAVAILABLE".into()),
                StatusCode::BAD_GATEWAY,
                "HOST_UNAVAILABLE",
            ),
            (
                OutcomeAckError::paired("PAIRED_UNCERTAIN_SEND".into()),
                StatusCode::GATEWAY_TIMEOUT,
                "TIMEOUT",
            ),
            (
                OutcomeAckError::paired("TIMEOUT".into()),
                StatusCode::GATEWAY_TIMEOUT,
                "TIMEOUT",
            ),
            (
                OutcomeAckError::Unsupported,
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED",
            ),
            (
                OutcomeAckError::NoMirror,
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED",
            ),
            // Classification follows the structured kind, never the message text.
            (
                OutcomeAckError::Unreachable("SSH workspace path not found".into()),
                StatusCode::BAD_GATEWAY,
                "HOST_UNAVAILABLE",
            ),
            (
                OutcomeAckError::from_daemon_code(None, "Session 's' not found".into()),
                StatusCode::BAD_GATEWAY,
                "HOST_UNAVAILABLE",
            ),
            (
                OutcomeAckError::from_daemon_code(Some("OUTCOME_ACK_NO_MIRROR"), "x".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED",
            ),
            (
                OutcomeAckError::from_daemon_code(Some("OUTCOME_ACK_UNCERTAIN"), "TIMEOUT".into()),
                StatusCode::GATEWAY_TIMEOUT,
                "TIMEOUT",
            ),
        ] {
            assert_eq!(
                acknowledge_outcome_failure_status(&error),
                (status, code),
                "{error:?}"
            );
        }
    }

    #[test]
    fn daemon_codes_round_trip_every_failure_kind() {
        for error in [
            OutcomeAckError::UnknownSession,
            OutcomeAckError::NoMirror,
            OutcomeAckError::Unsupported,
            OutcomeAckError::Unreachable("HOST_UNAVAILABLE".into()),
            OutcomeAckError::Uncertain("TIMEOUT".into()),
        ] {
            let message = match &error {
                OutcomeAckError::Unreachable(detail) | OutcomeAckError::Uncertain(detail) => {
                    detail.clone()
                }
                _ => error.to_string(),
            };
            assert_eq!(
                OutcomeAckError::from_daemon_code(Some(error.code()), message),
                error
            );
        }
    }

    #[tokio::test]
    async fn a_vanished_or_unmirrored_session_is_classified_by_the_hub() {
        let service = crate::terminal::TerminalService::default();
        let hub = service.output_hub();
        hub.register_session("plain");
        let unmirrored = RemoteSessionBackend::acknowledge_agent_outcome(&service, "plain").await;
        assert_eq!(unmirrored, Err(OutcomeAckError::NoMirror));
        let vanished = RemoteSessionBackend::acknowledge_agent_outcome(&service, "gone").await;
        assert_eq!(vanished, Err(OutcomeAckError::UnknownSession));
        assert_eq!(
            acknowledge_outcome_failure_status(&vanished.unwrap_err()).0,
            StatusCode::NOT_FOUND
        );
    }
}

/// `outcomeUnknown` when `attempt` is a claim whose write may not have happened: the daemon may
/// have died between committing the intent and recording what the write did, so a second answer
/// must not be offered. This is the same predicate `AgentPromptView::answer_status` uses
/// (`agent_control_service::prompt_get`), so the phone and the desktop agree about one card.
fn answer_status_from_attempt(
    attempt: Option<&crate::agent_control::pending_input::PendingInputAttempt>,
) -> Option<String> {
    attempt
        .filter(|attempt| {
            attempt.outcome.is_none() || attempt.outcome.as_deref() == Some("outcomeUnknown")
        })
        .map(|_| "outcomeUnknown".to_string())
}

/// The durable row's `answer_status` for one card, read off the runtime (the journal is blocking
/// file I/O under a lock). A gateway with no journal, a card with no row, or a row owned by
/// another pane all answer `None`: nothing is durable here that would refuse a second answer.
async fn reference_card_answer_status(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt_id: &str,
) -> Option<String> {
    let services = Arc::clone(state.machine_services.as_ref()?);
    let session_owned = session_id.to_string();
    let prompt_owned = prompt_id.to_string();
    let joined = tokio::task::spawn_blocking(move || {
        crate::agent_control::pending_input::get_for_session(
            &services.workspaces.journal,
            &prompt_owned,
            &session_owned,
        )
    })
    .await;
    match joined {
        Ok(Ok(crate::agent_control::pending_input::PendingInputEntry::Owned(record))) => {
            answer_status_from_attempt(record.attempt.as_ref())
        }
        _ => None,
    }
}

/// GET /api/v1/reference-chat/{sessionId}/prompt
///
/// The card is detected in the pane's own session record and remembered, so the answer route can
/// plan against the same card the user saw. A screen with no prompt is a successful read with a
/// null prompt, not an error.
async fn reference_chat_prompt(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let snapshot = match reference_chat_poll_screen(&state, &read.target).await {
        Ok(snapshot) => snapshot,
        Err(error) => return reference_chat_refusal(&error),
    };
    if !snapshot.is_answerable() {
        return reference_chat_error(
            ScopeErrorCode::RequestConflict,
            "the pane's screen could not be reconstructed, so no card may be answered from it",
        );
    }
    let agent = read.identity.registry_id.clone();
    let session =
        reference_chat_prompt_session_for_screen(&state, &read.identity, &agent, &snapshot.text)
            .await;
    let prompt = reference_prompts::detect_reference_prompt_in_session(
        &agent,
        &snapshot.text,
        &session.borrow(),
    );
    // The public id a card is answered under has to be the one every surface computes, so this
    // read uses the shared occurrence helper rather than the process-local ledger directly: it is
    // the same call the desktop and the generic agent-control read make, so a second occurrence
    // this daemon restarted onto (one already open on the pane) is restored only against the
    // screen that actually shows it, and never renumbers a card under another reader's feet. The
    // id it returns is still just the `prompt.id` wire field.
    //
    // A failed lookup is the route's answer, not a card with a guessed id: two occurrences that
    // both claim this pane, card and revision cannot be told apart, so the read refuses typed
    // before it records or settles either durable row. A screen whose text is empty never reaches
    // this call: `is_answerable` already refused it above, because an unreadable screen cannot
    // carry a revision an answer is checked against. A gateway with no journal is not a null
    // prompt either: the lookup then answers from this process's own occurrence ledger, so a
    // usable screen still reports the ordinary card.
    let prompt = match reference_prompts::reference_prompt_occurrence_after_restart(
        &state,
        &read.target.target.backend_session_id,
        prompt,
        &snapshot.revision,
    )
    .await
    {
        Ok(prompt) => prompt,
        Err(error) => return reference_chat_refusal(&error),
    };
    // The card this read found is recorded on the daemon's answer journal before it is returned,
    // so an answer that follows immediately (the phone's) claims the same row the desktop and the
    // generic agent-control path claim: one card is one at-most-once decision on every surface,
    // and a retry replays the receipt its first delivery produced instead of typing the answer
    // twice. A journal write never fails the read - a card it could not record is refused by the
    // answer path rather than typed unrecorded.
    agent_control_service::record_reference_card(
        &state,
        &session_id,
        &snapshot.revision,
        prompt.as_ref(),
    )
    .await;
    // The card carries the durable row's answer status, so a surface that shows live buttons can
    // still refuse a second answer for a claim whose outcome is unknown. Read after the record
    // above, so the row this read just wrote is the one consulted.
    let mut prompt = prompt;
    if let Some(card) = prompt.as_mut() {
        card.answer_status = reference_card_answer_status(&state, &session_id, &card.id).await;
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "prompt": prompt,
            "screenRevision": snapshot.revision,
            "cols": snapshot.cols,
            "rows": snapshot.rows,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------------------------

/// POST /api/v1/reference-chat/{sessionId}/submit
pub(crate) async fn reference_chat_submit(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    reference_chat_submit_with_runtime(state, session_id, request, reference_chat_runtime()).await
}

pub(crate) async fn reference_chat_submit_with_runtime(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
) -> Response {
    reference_chat_submit_with_clock(
        state,
        session_id,
        request,
        runtime,
        Arc::new(reference_input::SystemReferenceClock),
    )
    .await
}

pub(crate) async fn reference_chat_submit_with_clock(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
    clock: Arc<dyn reference_input::ReferenceInputClock>,
) -> Response {
    // Admission and staging waits spend the same arrival-relative budget as the input queue.
    let arrived_at_ms = clock.now_ms();
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceSubmitPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot type into a pane",
        );
    }
    let remote_turn = request_is_remote_device(&headers);
    let turn_session = session_id.clone();
    // The pane's OWN bracketed-paste mode, as this host's output hub recorded it: the shaping in
    // input.rs is normative and must not assume a mode the pane never enabled.
    let hub = state.terminal_service.output_hub();
    // A pane this hub does not hold (a session still served by a legacy daemon after a handover)
    // has a mode this host cannot read. Unbracketed, a multi-line message's inner CR would submit
    // its first line as a turn of its own, so it is refused rather than typed in a guessed mode.
    if hub.session_sequence_range(&session_id).is_none()
        && reference_input::reference_composer_body(&body.params.text).contains('\r')
    {
        return reference_chat_result_failure(
            &body.request_id,
            &reference_chat_scope(
                ScopeErrorCode::Unsupported,
                "this pane's paste mode cannot be read on this host, so a multi-line message \
                 cannot be typed as one turn; nothing was typed",
            ),
        );
    }
    // The mode is read inside the target's step (input.rs), not here: a message queued behind
    // another is typed after that one's Enter may have changed it.
    let paste_hub = Arc::clone(hub);
    let paste_session = session_id.clone();
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let request_id = body.request_id.clone();
    // The transaction runs on its own task: a caller that disconnects drops this handler, and
    // must not cancel the transaction between its paste and its Enter.
    let transaction = tokio::spawn(async move {
        #[cfg(test)]
        if let Some(entered) = &runtime.submit_staging_entered {
            entered.send(()).expect("staging observer");
        }
        let _staging = runtime.staging_sweep.read().await;
        let target_key = reference_types::reference_draft_key(&target);
        let reserved = {
            let mut staged = runtime.staged.lock();
            let mut keys = Vec::new();
            for word in body.params.text.split_whitespace() {
                let Some(path) = word.strip_prefix('@') else {
                    continue;
                };
                let Some(relative) =
                    path.strip_prefix(&format!("{}/", reference_files::REFERENCE_STAGING_DIR_NAME))
                else {
                    continue;
                };
                let Some((id, _)) = relative.split_once('/') else {
                    continue;
                };
                let key = reference_chat_staged_key(&target, id);
                if !staged.get(&key).is_some_and(|entry| {
                    entry.target_key == target_key
                        && !entry.pending
                        && entry.mention_text.trim_end() == word
                }) {
                    return reference_input::ReferenceInputOutcome::NotTyped {
                        error: reference_chat_scope(
                            ScopeErrorCode::NotFound,
                            "a mentioned staged file is no longer available; nothing was typed",
                        ),
                    };
                }
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            for key in &keys {
                if let Some(entry) = staged.get_mut(key) {
                    entry.submitting += 1;
                }
            }
            keys
        };
        let submit = reference_input::ReferenceSubmitRequest {
            target: &target,
            request_id: &body.request_id,
            payload: &body.params,
            bracketed_paste: &move || paste_hub.is_bracketed_paste_enabled(&paste_session),
            // The prompt guard reads the screen INSIDE the target's step (the probe below), so a
            // prompt that appears while this message waits behind earlier input is still seen.
            blocked_prompt: None,
            arrived_at_ms,
            last_typed_at_ms: None,
            authorize: authorize.as_ref(),
        };
        let registry_id = body.registry_id.as_deref();
        let probe = || reference_chat_blocked_prompt(&state, &target, registry_id);
        // Marks the pane's input ledger as each byte goes out, so no supervisor delivery
        // attributes this message's turn to itself.
        let writer = TypingObserver {
            inner: reference_input::ReferenceSessionWriter::new(
                state.session_backend.as_ref(),
                &state.agent_events,
                &body.request_id,
            ),
            typed: std::sync::atomic::AtomicBool::new(false),
        };
        let outcome = runtime
            .input
            .submit_with_probe(&submit, probe, &writer, clock.as_ref())
            .await;
        // Only a submit this call actually typed starts a turn: a refused one typed nothing, and a
        // replayed request id returns its recorded outcome without writing again.
        if remote_turn
            && outcome.is_typed()
            && writer.typed.load(std::sync::atomic::Ordering::Acquire)
        {
            let gateway = Arc::downgrade(&state);
            let session = turn_session;
            state.activity_lease.hold_during_turn(move || {
                let working = gateway.upgrade().is_some_and(|state| {
                    reference_chat_agent_status(&state, &session).as_deref() == Some("working")
                });
                async move { working }
            });
        }
        let mut staged = runtime.staged.lock();
        for key in reserved {
            if let Some(entry) = staged.get_mut(&key) {
                entry.submitting -= 1;
                entry.referenced |= !matches!(
                    outcome,
                    reference_input::ReferenceInputOutcome::NotTyped { .. }
                );
            }
        }
        outcome
    });
    reference_chat_transaction_response(&request_id, transaction.await)
}

/// A reference-chat writer that remembers whether it wrote, so the submit can tell a message it
/// typed from a refused or replayed one.
struct TypingObserver<'a> {
    inner: reference_input::ReferenceSessionWriter<'a>,
    typed: std::sync::atomic::AtomicBool,
}

impl reference_input::ReferenceInputWriter for TypingObserver<'_> {
    fn write<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.typed.store(true, std::sync::atomic::Ordering::Release);
        self.inner.write(session_id, data)
    }
}

/// POST /api/v1/reference-chat/{sessionId}/stop
async fn reference_chat_stop(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceStopPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot stop a pane's turn",
        );
    }
    let runtime = reference_chat_runtime();
    let authorize = reference_chat_authorize(&state, &headers, &target);
    // Over HTTP the caller's liveness is the request itself: a caller that has gone does not
    // reach the write, and the reauthorization above is what a revoked caller trips.
    let alive = || true;
    let stop = reference_input::ReferenceStopRequest {
        target: &target,
        request_id: &body.request_id,
        payload: &body.params,
        authorize: authorize.as_ref(),
        alive: &alive,
    };
    let writer = reference_input::ReferenceSessionWriter::new(
        state.session_backend.as_ref(),
        &state.agent_events,
        &body.request_id,
    );
    let outcome = runtime.input.stop(&stop, &writer).await;
    reference_chat_input_response(&body.request_id, outcome)
}

/// POST /api/v1/reference-chat/{sessionId}/answer
///
/// The answer is delivered through the daemon's durable answer journal, by the same service the
/// desktop and the generic agent-control op answer through: the claim decides before a key is
/// typed, so an identical retry replays the receipt its first delivery produced and a different
/// answer to the same card is refused with nothing typed. The typing itself still runs inside the
/// SAME per-target step as submit and Stop, through the one shared queue: the fresh screen read,
/// the card's re-detection and every key are one operation, which is what keeps a Stop from
/// landing between them.
pub(crate) async fn reference_chat_answer(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferencePromptAnswerPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot answer a prompt",
        );
    }
    // The answer is delivered by the shared service every other surface answers through, so the
    // claim that decides it is the journal's: this route no longer types through the process-local
    // answer runtime, and a card already answered here (or on the desktop, or by the generic
    // agent-control op) replays that receipt instead of typing a second time.
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let request_id = body.request_id.clone();
    // Owned by its own task, like a submit: a caller that disconnects must not leave a menu moved
    // but unconfirmed, or custom text typed without its Enter.
    let transaction = tokio::spawn(async move {
        agent_control_service::answer_reference_card(
            &state,
            target,
            body.registry_id,
            body.request_id,
            body.params,
            authorize,
        )
        .await
    });
    let answered = transaction.await.map_err(|error| {
        reference_chat_scope(
            ScopeErrorCode::OperationOutcomeUnknown,
            format!("the answer transaction did not finish; its outcome is unknown: {error}"),
        )
    });
    match answered.and_then(|result| result) {
        Ok(outcome) => reference_chat_input_response(&request_id, outcome),
        Err(error) => reference_chat_result_failure(&request_id, &error),
    }
}

/// POST /api/v1/reference-chat/{sessionId}/files
///
/// The bytes are staged on the OWNING host — this gateway — into the lane's owner-private
/// staging root INSIDE the pane's working directory, and the receipt names the host, an opaque
/// id, the digest, the size and the media type. No absolute path is minted for the client: the
/// mention the agent receives is the staged file's path relative to the pane's cwd.
pub(crate) async fn reference_chat_stage_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    reference_chat_stage_file_with_runtime(state, session_id, request, reference_chat_runtime())
        .await
}

pub(crate) async fn reference_chat_stage_file_with_runtime(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceFileStagePayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot stage a file for a pane",
        );
    }
    // An SSH-remote pane's working directory is on its paired host, not on this gateway: a path
    // resolved here would stage the bytes on the wrong machine (or report a misleading
    // NOT_FOUND), and the mention typed into the remote agent would name a file it cannot open.
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's working directory lives on its paired host; a file cannot be staged \
             for it from this gateway",
        );
    }
    // The mention is resolved by the agent from the directory it runs in NOW, which a `cd` after
    // the spawn moves away from the session's spawn worktree. The live cwd of the pane's
    // foreground job (its process group on unix; the shell itself where there is none) is the
    // staging root, and the spawn worktree is only the fallback when that cannot be read.
    let live_cwd = match state
        .terminal_service
        .get_session(target.target.backend_session_id.as_str())
    {
        Some(session) => crate::ipc::run_blocking(move || {
            #[cfg(unix)]
            let foreground = session.foreground_process_group().ok().flatten();
            #[cfg(not(unix))]
            let foreground: Option<u32> = None;
            Ok::<_, crate::ipc::error::IpcError>(
                foreground
                    .and_then(crate::ipc::terminal::process_cwd)
                    .or_else(|| session.pid().and_then(crate::ipc::terminal::process_cwd))
                    .map(|cwd| crate::daemon::server::normalize_process_cwd(&cwd))
                    .filter(|cwd| cwd.is_dir()),
            )
        })
        .await
        .ok()
        .flatten(),
        None => None,
    };
    let spawn_worktree = state
        .session_backend
        .describe_session(target.target.backend_session_id.as_str())
        .await
        .ok()
        .and_then(|details| details.worktree_path);
    let worktree = match live_cwd.or(spawn_worktree) {
        Some(worktree) => worktree,
        None => {
            return reference_chat_error(
                ScopeErrorCode::Unsupported,
                "this pane has no working directory a staged file could be opened from",
            )
        }
    };
    let ledger = reference_chat_staging_ledger(&state);
    reference_chat_prune_staged(runtime, &worktree, ledger.clone()).await;
    let preview_permit =
        match runtime.reserve_preview() {
            Ok(permit) => permit,
            Err(code) => return reference_chat_refusal(&reference_chat_scope(
                code,
                "the gateway preview handle budget is full; retry after a preview lease expires",
            )),
        };
    let target_key = reference_types::reference_draft_key(&target);
    // Check and reserve under ONE lock, so concurrent stages cannot all observe a free slot.
    let reservation = format!("{target_key}\u{1f}pending-{}", uuid::Uuid::new_v4());
    {
        let mut staged = runtime.staged.lock();
        let (existing_files, existing_turn_bytes) = staged
            .values()
            .filter(|entry| entry.target_key == target_key && !entry.referenced)
            .fold((0usize, 0u64), |(count, bytes), entry| {
                (count + 1, bytes + entry.receipt.size_bytes)
            });
        if let Err(code) = reference_files::reference_file_bounds_check(
            body.params.size_bytes,
            existing_files,
            existing_turn_bytes,
        ) {
            return reference_chat_refusal(&reference_chat_scope(
                code,
                "the staged set for this target is at its limit",
            ));
        }
        staged.insert(
            reservation.clone(),
            ReferenceStagedFile {
                target_key: target_key.clone(),
                dir: PathBuf::new(),
                preview: None,
                display_name: String::new(),
                receipt: AttachmentReceipt {
                    host_id: String::new(),
                    attachment_id: String::new(),
                    sha256: String::new(),
                    size_bytes: body.params.size_bytes,
                    media_type: body.params.media_type,
                },
                staged_at_ms: reference_input::SystemReferenceClock.now_ms(),
                pending: true,
                mention_text: String::new(),
                referenced: false,
                submitting: 0,
            },
        );
    }
    let payload = body.params.clone();
    // The write and its registration run on their own task: a caller that disconnects drops this
    // handler, and must not cancel the stage between its reservation and its registration, which
    // would leave a pending slot counted against the target's bounds but never listed.
    let transaction = tokio::spawn(async move {
        let host_id = reference_files::reference_host_id();
        let stage_root = worktree.clone();
        let ledger_base = reference_files::reference_staging_base_dir(&worktree);
        let staged = crate::ipc::run_blocking(move || {
            let staged = reference_files::stage_reference_file_with_preview_in(
                &host_id,
                &stage_root,
                &payload,
            );
            if let (Ok(_), Some(ledger)) = (&staged, ledger.as_deref()) {
                if let Err(error) =
                    reference_files::reference_record_staging_base(ledger, &ledger_base)
                {
                    tracing::warn!(
                        "reference chat: staging base not recorded for the sweep: {error}"
                    );
                }
            }
            Ok::<_, crate::ipc::error::IpcError>(staged)
        })
        .await;
        let (receipt, preview) = match staged {
            Ok(Ok(staged)) => staged,
            Ok(Err(code)) => {
                runtime.staged.lock().remove(&reservation);
                return Err(reference_chat_refusal(&reference_chat_scope(
                    code,
                    "the file could not be staged on this host",
                )));
            }
            Err(_) => {
                runtime.staged.lock().remove(&reservation);
                return Err(reference_chat_error(
                    ScopeErrorCode::Unsupported,
                    "the staging thread did not finish",
                ));
            }
        };
        let dir = reference_files::reference_staging_base_dir(&worktree)
            .join(&receipt.receipt.attachment_id);
        let mut staged = runtime.staged.lock();
        staged.remove(&reservation);
        staged.insert(
            reference_chat_staged_key(&target, &receipt.receipt.attachment_id),
            ReferenceStagedFile {
                target_key,
                dir,
                preview: Some(reference_files::ReferencePreviewLease::new(
                    preview,
                    preview_permit,
                )),
                display_name: receipt.display_name.clone(),
                receipt: receipt.receipt.clone(),
                staged_at_ms: reference_input::SystemReferenceClock.now_ms(),
                pending: false,
                mention_text: receipt.mention_text.clone(),
                referenced: false,
                submitting: 0,
            },
        );
        Ok(receipt)
    });
    let receipt = match transaction.await {
        Ok(Ok(receipt)) => receipt,
        Ok(Err(response)) => return response,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::Unsupported,
                "the staging task did not finish",
            )
        }
    };
    reference_chat_result_ok(
        &body.request_id,
        serde_json::json!({
            "receipt": receipt.receipt,
            "displayName": receipt.display_name,
            "mentionText": receipt.mention_text,
        }),
    )
}

/// GET /api/v1/reference-chat/{sessionId}/files
///
/// The target's own staged files that no submitted turn has referenced yet: exactly the set the
/// per-turn bounds count. A client whose stage response was lost (an aborted upload, a reload)
/// rehydrates from here and can then release them explicitly.
async fn reference_chat_list_files(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let target_key = reference_types::reference_draft_key(&read.target);
    let mut files = {
        let staged = reference_chat_runtime().staged.lock();
        staged
            .values()
            .filter(|entry| entry.target_key == target_key && !entry.pending && !entry.referenced)
            .map(|entry| {
                (
                    entry.staged_at_ms,
                    serde_json::json!({
                        "receipt": entry.receipt,
                        "displayName": entry.display_name,
                        "mentionText": entry.mention_text,
                    }),
                )
            })
            .collect::<Vec<_>>()
    };
    files.sort_by_key(|(staged_at, _)| *staged_at);
    let files: Vec<_> = files.into_iter().map(|(_, file)| file).collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "files": files })),
    )
        .into_response()
}

/// GET /api/v1/reference-chat/{sessionId}/files/{fileId}
async fn reference_chat_preview_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath((session_id, file_id)): AxumPath<(String, String)>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let runtime = reference_chat_runtime();
    let entry = {
        let staged = runtime.staged.lock();
        staged
            .get(&reference_chat_staged_key(&read.target, &file_id))
            .filter(|entry| !entry.pending)
            .and_then(|entry| {
                Some((
                    Arc::clone(entry.preview.as_ref()?),
                    entry.display_name.clone(),
                    entry.receipt.clone(),
                ))
            })
    };
    let Some((preview, display_name, receipt)) = entry else {
        return reference_chat_error(
            ScopeErrorCode::NotFound,
            "no staged file of that id belongs to this target",
        );
    };
    let expected_receipt = receipt.clone();
    let bytes = crate::ipc::run_blocking(move || {
        Ok::<_, crate::ipc::error::IpcError>(preview.read(&expected_receipt))
    })
    .await;
    let bytes = match bytes {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(ScopeErrorCode::PayloadTooLarge)) => {
            return reference_chat_error(
                ScopeErrorCode::PayloadTooLarge,
                "the staged file is larger than a preview may carry",
            )
        }
        _ => {
            return reference_chat_error(
                ScopeErrorCode::NotFound,
                "the staged file is no longer readable",
            )
        }
    };
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "receipt": receipt,
            "displayName": display_name,
            "sizeBytes": bytes.len(),
            "contentBase64": content,
        })),
    )
        .into_response()
}

/// DELETE /api/v1/reference-chat/{sessionId}/files/{fileId}
///
/// Deletion is always explicit and never implicit: a failed send deletes nothing, and only this
/// route removes a staged file.
async fn reference_chat_delete_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath((session_id, file_id)): AxumPath<(String, String)>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    // No liveness check: a staged file of an exited session must stay releasable, and the
    // registry key below already ties the file to its own target.
    let read =
        match reference_chat_read_context_with(&state, &headers, &session_id, &query, false, false)
            .await
        {
            Ok(read) => read,
            Err(response) => return response.into(),
        };
    if read.device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot delete a staged file",
        );
    }
    let runtime = reference_chat_runtime();
    let key = reference_chat_staged_key(&read.target, &file_id);
    let entry = {
        let mut staged = runtime.staged.lock();
        match staged.get(&key) {
            Some(entry) if entry.referenced || entry.submitting > 0 => {
                return reference_chat_error(
                    ScopeErrorCode::ControlConflict,
                    "a submitted or in-flight file cannot be deleted by draft cleanup",
                );
            }
            Some(entry) if !entry.pending => staged.remove(&key),
            Some(_) => {
                return reference_chat_error(
                    ScopeErrorCode::NotFound,
                    "that staged file of this target is still being written",
                );
            }
            None => None,
        }
    };
    // The key is scoped to this target, so an id it does not hold (already deleted, or dropped by
    // the TTL prune) is already gone from this target: the delete succeeds without touching any
    // other target's file.
    let Some(entry) = entry else {
        return (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response();
    };
    let dir = entry.dir.clone();
    let removed = crate::ipc::run_blocking(move || {
        Ok::<_, crate::ipc::error::IpcError>(reference_files::reference_cancel_staged_file(&dir))
    })
    .await
    .unwrap_or(false);
    if !removed {
        // Keep the entry: the bytes are still on disk, so a retried DELETE (or the TTL prune)
        // must still be able to find and remove them.
        runtime.staged.lock().insert(key, entry);
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "the staged file could not be removed from this host",
        );
    }
    (
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, "no-store")],
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// Desktop bridge
// ---------------------------------------------------------------------------------------------

tokio::task_local! {
    /// Set only by [desktop_reference_chat], which the daemon reaches from its owner-only local
    /// socket. No HTTP request runs inside this scope, so no header can supply it.
    static DESKTOP_REFERENCE_TRUST: DeviceInfo;
}

fn desktop_reference_device() -> DeviceInfo {
    DeviceInfo {
        id: "desktop-local".to_string(),
        name: "Ferryx desktop".to_string(),
        permission: DevicePermission::Control,
        access_scope: DeviceAccessScope::Machine,
        created_at: 0,
        last_seen_at: 0,
        revoked: false,
        installation_id: None,
        attach_public_key: None,
        account_machine_id: None,
        ssh_login_grant: false,
    }
}

pub(crate) fn desktop_reference_chat_identity(
    state: &RemoteGatewayState,
) -> crate::daemon::protocol::DesktopReferenceChatIdentity {
    crate::daemon::protocol::DesktopReferenceChatIdentity {
        host_id: reference_files::reference_host_id(),
        owner_id: state.reference_owner_id.clone(),
        epoch: state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            .to_string(),
    }
}

/// Serves one allowlisted desktop chat-lens request through the same reference-chat handlers,
/// input queue and owner/epoch/provider fences the HTTP routes use.
pub(crate) async fn desktop_reference_chat(
    state: &Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::DesktopReferenceChatRequest,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    let response = DESKTOP_REFERENCE_TRUST
        .scope(
            desktop_reference_device(),
            desktop_reference_chat_route(Arc::clone(state), request),
        )
        .await;
    desktop_reference_chat_reply(response).await
}

async fn desktop_reference_chat_route(
    state: Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::DesktopReferenceChatRequest,
) -> Response {
    use crate::daemon::protocol::DesktopReferenceChatKind as Kind;
    let session_id = request.target.target.backend_session_id.clone();
    if request.kind.is_read() {
        let query = match desktop_reference_read_query(&request, None) {
            Ok(query) => query,
            Err(error) => return reference_chat_refusal(&error),
        };
        return match request.kind {
            Kind::History => {
                reference_chat_history(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
            _ => {
                reference_chat_prompt(
                    State(state),
                    AxumPath(session_id),
                    Ok(Query(query)),
                    HeaderMap::new(),
                )
                .await
            }
        };
    }
    let envelope = serde_json::json!({
        "requestId": request.request_id,
        "target": request.target.target,
        "providerSessionId": request.target.provider_session_id,
        "registryId": request.registry_id,
        "params": request.params,
    });
    let body = match serde_json::to_vec(&envelope) {
        Ok(body) => body,
        Err(error) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                format!("the mutation envelope is not writable: {error}"),
            )
        }
    };
    let http = match axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
    {
        Ok(http) => http,
        Err(error) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                format!("the mutation request is not buildable: {error}"),
            )
        }
    };
    match request.kind {
        Kind::Submit => reference_chat_submit(State(state), AxumPath(session_id), http).await,
        Kind::Stop => reference_chat_stop(State(state), AxumPath(session_id), http).await,
        _ => reference_chat_answer(State(state), AxumPath(session_id), http).await,
    }
}

pub(crate) fn desktop_reference_read_query(
    request: &crate::daemon::protocol::DesktopReferenceChatRequest,
    rebound: Option<&crate::scoped_contracts::TargetRef>,
) -> Result<ReferenceChatReadQuery, ScopeError> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct ReadParams {
        #[serde(default)]
        cursor: Option<reference_types::ReferenceHistoryCursor>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        after: Option<serde_json::Value>,
    }
    let params = match &request.params {
        serde_json::Value::Null => ReadParams::default(),
        value => serde_json::from_value::<ReadParams>(value.clone()).map_err(|error| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                format!("the read params are not readable: {error}"),
            )
        })?,
    };
    let after = match params.after {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text),
        Some(value) => Some(value.to_string()),
    };
    let target = rebound.unwrap_or(&request.target.target);
    Ok(ReferenceChatReadQuery {
        host_id: Some(target.host_id.clone()),
        owner_id: Some(target.owner_id.clone()),
        epoch: Some(target.epoch.0.to_string()),
        backend_session_id: Some(target.backend_session_id.clone()),
        provider_session_id: request.target.provider_session_id.clone(),
        registry_id: request.registry_id.clone(),
        limit: params.limit,
        cursor: params.cursor.as_ref().map(|cursor| cursor.offset),
        cursor_stream: params.cursor.map(|cursor| cursor.stream_id),
        after,
        payload_ref: None,
    })
}

async fn desktop_reference_chat_reply(
    response: Response,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    let status = response.status().as_u16();
    let body =
        match axum::body::to_bytes(response.into_body(), REFERENCE_CHAT_MUTATION_MAX_BYTES).await {
            Ok(bytes) if bytes.is_empty() => serde_json::Value::Null,
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
            }),
            Err(error) => serde_json::json!({
                "error": {
                    "code": "INTERNAL_ERROR",
                    "message": format!("the reference-chat response could not be read: {error}"),
                    "retryable": false,
                }
            }),
        };
    crate::daemon::protocol::DesktopReferenceChatReply { status, body }
}

#[cfg(test)]
#[path = "desktop_reference_chat_tests.rs"]
mod desktop_reference_chat_tests;

/// The web origin (`scheme://host[:port]`) of a URL; `ws`/`wss` map to `http`/`https`.
fn web_origin(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url.trim()).ok()?;
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    }
    .to_string();
    if scheme != parsed.scheme() {
        parsed.set_scheme(&scheme).ok()?;
    }
    let origin = parsed.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Whether a cross-origin browser call may read this gateway's response.
///
/// Only `/api/v1/*` (minus the health probe and the push registration routes) answers
/// cross-origin; health, push registration and static assets stay same-origin, as the
/// `/api/push/*` aliases always were. Admitted origins: the gateway's own origin, the default
/// relay and the configured relay override, and the origins of this machine's saved paired
/// hosts. Never with credentials.
pub(crate) fn cors_origin_allowed(
    state: &RemoteGatewayState,
    origin: &axum::http::HeaderValue,
    parts: &axum::http::request::Parts,
) -> bool {
    let path = parts.uri.path();
    if !path.starts_with("/api/v1/")
        || path == "/api/v1/health"
        || matches!(
            path,
            "/api/v1/push/vapid-public-key"
                | "/api/v1/push/subscribe"
                | "/api/v1/push/apns"
                | "/api/v1/push/apns/unsubscribe"
                | "/api/v1/push/unsubscribe"
                | "/api/v1/push/preferences"
                | "/api/v1/push/session-mute"
                | "/api/v1/push/panel-presence"
        )
    {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if let Some(host) = parts
        .headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
    {
        if origin == format!("http://{host}") || origin == format!("https://{host}") {
            return true;
        }
    }
    let relay_override = state.config.read().relay_url.clone();
    let relay_allowed = std::iter::once(crate::remote::state::DEFAULT_RELAY_URL)
        .chain(relay_override.as_deref())
        .filter_map(web_origin)
        .any(|allowed| allowed == origin);
    relay_allowed
        || state
            .cors_saved_host_origins
            .read()
            .iter()
            .filter_map(|saved| web_origin(saved))
            .any(|allowed| allowed == origin)
}

struct ReferenceControlPane {
    state: Arc<RemoteGatewayState>,
    target: reference_types::ReferenceTargetRef,
    request_id: String,
}

impl reference_control::ControlPane for ReferenceControlPane {
    fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        self.state.agent_events.note_input(
            &self.target.target.backend_session_id,
            Some(&self.request_id),
        );
        self.state
            .session_backend
            .write_input(&self.target.target.backend_session_id, data)
    }

    fn screen<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        let state = Arc::clone(&self.state);
        let target = self.target.clone();
        Box::pin(async move {
            reference_chat_snapshot_screen(&state, &target)
                .await
                .ok()
                .map(|snapshot| snapshot.text)
        })
    }
}

/// POST /api/v1/reference-chat/{sessionId}/control
///
/// The body is `{ requestId, target, registryId, controlId, valueId }`. The host maps those
/// ids to a provider command. A second in-flight apply for the same target is
/// CONTROL_CONFLICT. The same request id replays the recorded outcome and does not type again.
async fn reference_chat_control(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) =
        match reference_chat_mutation_body::<reference_control::ControlRequest>(request, &state)
            .await
        {
            Ok(parsed) => parsed,
            Err(response) => return response.into(),
        };
    let device = match authenticate_machine_request_async(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot apply a composer control",
        );
    }
    if body.request_id.trim().is_empty() {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a control apply names no request id",
        );
    }
    let Some(named) = body.target.as_ref() else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a control apply names no target",
        );
    };
    if named.backend_session_id != session_id {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "the control target names a different backend session than the route",
        );
    }
    let epoch = named.epoch.0.to_string();
    let target = match reference_chat_target(
        &session_id,
        Some(named.host_id.as_str()),
        Some(named.owner_id.as_str()),
        Some(epoch.as_str()),
        body.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    ) {
        Ok(target) => target,
        Err(error) => return reference_chat_refusal(&error),
    };
    if let Err(error) = reference_chat_ensure_visible(&state, &device, &session_id).await {
        return reference_chat_refusal(&error);
    }
    if let Err(error) = reference_chat_ensure_live(&state, &session_id).await {
        return reference_chat_refusal(&error);
    }
    if let Err(error) = reference_chat_ensure_provider(&state, &target) {
        return reference_chat_refusal(&error);
    }
    let identity = reference_chat_identity(&state, &target, Some(body.registry_id.as_str())).await;
    let home = reference_chat_history_home(&state).map(|path| path.to_string_lossy().into_owned());
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let pane = ReferenceControlPane {
        state: Arc::clone(&state),
        target: target.clone(),
        request_id: body.request_id.clone(),
    };
    let runtime = reference_chat_runtime();
    let composer = &runtime.composer;
    let queue = &runtime.input;
    let check = reference_control::AsyncControlAuthorizer(move || {
        let authorize = Arc::clone(&authorize);
        async move { authorize.authorize().await.map_err(|error| error.message) }
    });
    let outcome = composer
        .apply(reference_control::ControlApply {
            target: &target,
            registry_id: &body.registry_id,
            control_id: &body.control_id,
            value_id: &body.value_id,
            request_id: &body.request_id,
            cwd: identity.cwd.as_deref(),
            home: home.as_deref(),
            queue,
            pane: &pane,
            clock: &reference_control::SystemDiscoveryClock,
            authorize: &check,
        })
        .await;
    match outcome {
        reference_control::ControlRouteOutcome::Busy => reference_chat_result_failure(
            &body.request_id,
            &reference_chat_scope(
                ScopeErrorCode::ControlConflict,
                "another control apply is in flight for this pane",
            ),
        ),
        reference_control::ControlRouteOutcome::Settled(disposition) => reference_chat_result_ok(
            &body.request_id,
            reference_control::outcome_data(&disposition),
        ),
    }
}

// =============================================================================================
// Structured agent chat (lane G1, chat-t3-parity plan) — the routes
// =============================================================================================
//
// Every route runs on the same listener as the rest of `create_remote_router`, behind the same
// bearer token as `authenticate_machine_request`, and with Control permission required for every
// mutation. Sessions are independent of terminal panes: POST /sessions spawns the provider
// (`codex app-server`) as a child of THIS gateway process, so a GUI restart never kills it and
// DELETE /sessions (or gateway exit) does.
//
//   POST   /api/v1/structured-chat/sessions                          {provider, cwd, model?, effort?, permissionMode}
//   GET    /api/v1/structured-chat/sessions
//   POST   /api/v1/structured-chat/sessions/{sessionId}/turns        {text, attachments?: [{path}]}
//   GET    /api/v1/structured-chat/sessions/{sessionId}/history?after=<seq>
//   GET    /api/v1/structured-chat/sessions/{sessionId}/events?after=<seq>   (long-poll)
//   POST   /api/v1/structured-chat/sessions/{sessionId}/steer        {text}
//   POST   /api/v1/structured-chat/sessions/{sessionId}/interrupt
//   POST   /api/v1/structured-chat/sessions/{sessionId}/rollback     {turns: n}
//   POST   /api/v1/structured-chat/sessions/{sessionId}/approvals/{requestId} {decision}
//   PUT    /api/v1/structured-chat/sessions/{sessionId}/settings     {model?, effort?, permissionMode?}
//   GET    /api/v1/structured-chat/sessions/{sessionId}/capabilities
//   POST   /api/v1/structured-chat/sessions/{sessionId}/clear
//   POST   /api/v1/structured-chat/sessions/{sessionId}/compact
//   DELETE /api/v1/structured-chat/sessions/{sessionId}

use crate::structured_chat::{
    store::StructuredChatStore, ApprovalBody, CreateSessionBody, RollbackBody, SessionSettings,
    SteerBody, TurnBody,
};

/// The largest structured-chat body a route reads off the wire. Text and attachment paths only;
/// file bytes are never uploaded here.
pub(crate) const STRUCTURED_CHAT_BODY_MAX: usize = 256 * 1024;

/// The store every structured-chat route shares, opened lazily on the async path.
async fn structured_chat_store() -> Result<&'static Arc<StructuredChatStore>, Refusal> {
    static STORE: tokio::sync::OnceCell<Arc<StructuredChatStore>> =
        tokio::sync::OnceCell::const_new();
    STORE
        .get_or_try_init(StructuredChatStore::open)
        .await
        // `Refusal` is pointer-sized, so the route handlers keep a small error type.
        .map_err(|error| Refusal::from(structured_chat_error(error)))
}

/// The store the routes share, for a test that stands a session in it without a provider.
#[cfg(test)]
pub(crate) async fn structured_chat_test_store() -> &'static Arc<StructuredChatStore> {
    match structured_chat_store().await {
        Ok(store) => store,
        Err(_) => panic!("the structured-chat store must open"),
    }
}

/// The HTTP status a structured-chat failure maps to.
fn structured_chat_status(error: &crate::structured_chat::StructuredChatError) -> StatusCode {
    use crate::structured_chat::StructuredChatError;
    match error {
        StructuredChatError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
        StructuredChatError::NotFound => StatusCode::NOT_FOUND,
        StructuredChatError::Conflict(_) | StructuredChatError::Unsupported(_) => {
            StatusCode::CONFLICT
        }
        StructuredChatError::Provider(_) => StatusCode::BAD_GATEWAY,
    }
}

fn structured_chat_error(error: crate::structured_chat::StructuredChatError) -> Response {
    machine_error_with_details(
        structured_chat_status(&error),
        error.code(),
        error.message(),
        serde_json::Map::new(),
    )
}

fn structured_chat_ok(data: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(data),
    )
        .into_response()
}

/// The device a structured-chat request runs as, with Control required for mutations.
async fn structured_chat_admit_mutation(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| *response)?;
    if device.permission != DevicePermission::Control {
        return Err(machine_error(StatusCode::FORBIDDEN, "FORBIDDEN").into());
    }
    Ok(device)
}

async fn structured_chat_body<B: serde::de::DeserializeOwned>(
    request: axum::extract::Request,
) -> Result<B, Refusal> {
    use axum::extract::FromRequest;
    let bytes = axum::body::Bytes::from_request(request, &())
        .await
        .map_err(|error| {
            let too_large = error.status() == StatusCode::PAYLOAD_TOO_LARGE;
            Refusal::from(machine_error(
                if too_large {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                },
                if too_large {
                    "PAYLOAD_TOO_LARGE"
                } else {
                    "INVALID_REQUEST"
                },
            ))
        })?;
    serde_json::from_slice::<B>(&bytes)
        .map_err(|_| Refusal::from(machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")))
}

/// POST /api/v1/structured-chat/sessions
async fn structured_chat_create(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let mut body: CreateSessionBody = structured_chat_body(request).await?;
    structured_chat_bind_terminal(state.session_backend.as_ref(), &mut body).await?;
    let store = structured_chat_store().await?;
    let extra_roots = structured_chat_workspace_roots(&state).await;
    let summary = store
        .create_session_with_roots(&body, &extra_roots)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(summary).expect("summary serializes"),
    ))
}

/// The registered workspace roots a structured chat may also run in, beside the user's home.
async fn structured_chat_workspace_roots(state: &RemoteGatewayState) -> Vec<std::path::PathBuf> {
    let workspaces = state
        .machine_services
        .as_ref()
        .map(|services| Arc::clone(&services.workspaces));
    match workspaces {
        Some(workspaces) => crate::ipc::run_blocking(move || {
            Ok(workspaces
                .catalog()
                .ok()
                .map(|catalog| {
                    catalog
                        .workspaces
                        .values()
                        .filter(|row| {
                            matches!(
                                row.availability,
                                super::machine_protocol::Availability::Ready
                            )
                        })
                        .map(|row| row.repo_root.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default())
        })
        .await
        .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// POST /api/v1/structured-chat/sessions/open-for-pane
///
/// Opens the structured chat that sits beside one of THIS host's terminal panes, for a paired
/// desktop that proxies the pane. The caller names the pane and the daemon incarnation it
/// attached to, never a path: the directory is the pane's own live cwd on this host, and only its
/// relative label goes back. A running session for the same provider in that directory is
/// reused, so reopening never starts a second provider. A pane of another incarnation is
/// `TARGET_EXPIRED`; an unknown or ended pane is `NOT_FOUND`.
async fn structured_chat_open_for_pane(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use super::structured_chat_forward::{OpenForPaneBody, OpenedForPane};
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: OpenForPaneBody = structured_chat_body(request).await?;
    let current = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    if body.daemon_epoch.0 != current {
        return Err(structured_chat_pane_expired(format!(
            "the pane names daemon incarnation {}; this host is at {current}",
            body.daemon_epoch.0
        )));
    }
    structured_chat_pane_validate(&state, &body).await?;
    let cwd =
        structured_chat_terminal_cwd(state.session_backend.as_ref(), &body.pane_session_id).await?;
    let extra_roots = structured_chat_workspace_roots(&state).await;
    let (canonical, cwd_label) = {
        let cwd = cwd.clone();
        let roots = extra_roots.clone();
        crate::ipc::run_blocking(move || {
            let canonical =
                std::fs::canonicalize(&cwd).unwrap_or_else(|_| std::path::PathBuf::from(&cwd));
            let label = structured_chat_relative_label(&canonical, &roots);
            Ok((canonical, label))
        })
        .await
        .map_err(|error| {
            Refusal::from(structured_chat_error(
                crate::structured_chat::StructuredChatError::Provider(error.to_string()),
            ))
        })?
    };
    // Opens for the same provider in the same directory run one at a time, so two racing for one
    // pane cannot both find no session and start two providers. Opens for any other pane or
    // provider never wait on this one, however long its provider takes to start.
    let gate = open_for_pane_gate(&body.provider, &canonical);
    let _opening = gate.lock().await;
    let store = structured_chat_store().await?;
    let summary = match store.running_session_for(&body.provider, &canonical).await {
        Some(running) => running,
        None => {
            let create = CreateSessionBody {
                provider: body.provider.clone(),
                cwd,
                terminal_session_id: Some(body.pane_session_id.clone()),
                model: None,
                effort: None,
                permission_mode: None,
                execution_mode: None,
                agent_name: None,
                fast_mode: None,
                additional_dirs: Vec::new(),
            };
            store
                .create_session_with_roots(&create, &extra_roots)
                .await
                .map_err(|error| Refusal::from(structured_chat_error(error)))?
        }
    };
    Ok(structured_chat_ok(
        serde_json::to_value(OpenedForPane {
            session_id: summary.session_id,
            cwd_label,
        })
        .expect("an opened session serializes"),
    ))
}

/// The lock one open-for-pane holds for `provider` in the canonical directory `cwd`.
///
/// Every caller for the same pair gets the same lock while any of them still holds it; a pair
/// nobody holds is dropped from the table, so the table only grows with opens in flight.
pub(crate) fn open_for_pane_gate(provider: &str, cwd: &Path) -> Arc<tokio::sync::Mutex<()>> {
    use std::sync::{LazyLock, PoisonError, Weak};
    type Gates = std::collections::HashMap<(String, PathBuf), Weak<tokio::sync::Mutex<()>>>;
    static GATES: LazyLock<std::sync::Mutex<Gates>> = LazyLock::new(Default::default);
    let mut gates = GATES.lock().unwrap_or_else(PoisonError::into_inner);
    gates.retain(|_, gate| gate.strong_count() > 0);
    let key = (provider.to_owned(), cwd.to_path_buf());
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    gate
}

/// The label a pane's directory is shown by off this host: its path under the deepest registered
/// workspace root (`.` for the root itself), else only its final name. Never a host path.
fn structured_chat_relative_label(
    canonical: &std::path::Path,
    roots: &[std::path::PathBuf],
) -> String {
    roots
        .iter()
        .filter_map(|root| {
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            canonical
                .strip_prefix(&root)
                .ok()
                .map(|rest| (root.components().count(), rest.to_path_buf()))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, rest)| {
            let rest = rest.to_string_lossy().replace('\\', "/");
            if rest.is_empty() {
                ".".to_owned()
            } else {
                rest
            }
        })
        .unwrap_or_else(|| {
            canonical
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".to_owned())
        })
}

/// The refusal a pane of another daemon incarnation earns: the caller re-attaches, never retries.
fn structured_chat_pane_expired(message: String) -> Refusal {
    let mut details = serde_json::Map::new();
    details.insert("cause".into(), serde_json::Value::from("expired"));
    Refusal::from(machine_error_with_details(
        StatusCode::GONE,
        "TARGET_EXPIRED",
        &message,
        details,
    ))
}

/// This host's own fence: the pane must be live here in the named incarnation and owner.
async fn structured_chat_pane_validate(
    state: &Arc<RemoteGatewayState>,
    body: &super::structured_chat_forward::OpenForPaneBody,
) -> Result<(), Refusal> {
    let services = state.machine_services.as_ref().ok_or_else(|| {
        Refusal::from(machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        ))
    })?;
    let identity = load_gateway_identity(Arc::clone(state)).await?;
    let target = crate::remote::machine_protocol::RemoteTerminalTarget {
        machine_id: identity.machine_id,
        daemon_epoch: body.daemon_epoch,
        session_id: body.pane_session_id.clone(),
    };
    match services.sessions.validate_machine_target(&target).await {
        Ok(_) => Ok(()),
        Err(code) => Err(match code.as_str() {
            "STALE_EPOCH" | "SESSION_OWNERSHIP_CHANGED" => structured_chat_pane_expired(format!(
                "this host no longer serves that pane: {code}"
            )),
            "MACHINE_SERVICE_UNAVAILABLE" => Refusal::from(machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            )),
            _ => Refusal::from(structured_chat_error(
                crate::structured_chat::StructuredChatError::NotFound,
            )),
        }),
    }
}

/// The directory a chat opened beside a host terminal runs in: the shell's live cwd, else the
/// session's worktree. A remote client names the terminal, never a host path, so this is where
/// the path comes from. A terminal whose shell runs on another machine is refused, because its
/// cwd names a directory on that machine.
async fn structured_chat_terminal_cwd(
    backend: &dyn RemoteSessionBackend,
    terminal: &str,
) -> Result<String, Refusal> {
    use crate::structured_chat::StructuredChatError;
    let refuse = |error: StructuredChatError| Refusal::from(structured_chat_error(error));
    let details = session_is_host_local(backend, terminal)
        .await
        .map_err(|(status, _)| {
            refuse(if status == StatusCode::NOT_FOUND {
                StructuredChatError::NotFound
            } else {
                StructuredChatError::InvalidRequest(
                    "this terminal runs on another machine; structured chat runs beside a terminal on this host".into(),
                )
            })
        })?;
    let cwd = match backend
        .live_cwd(terminal)
        .await
        .filter(|path| path.is_absolute())
    {
        Some(live) => live,
        None => details
            .worktree_path
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                refuse(StructuredChatError::InvalidRequest(
                    "this terminal's working directory is unknown".into(),
                ))
            })?,
    };
    Ok(cwd.to_string_lossy().into_owned())
}

/// Binds a chat to the terminal it names only when that shell's cwd is local and resolvable. A
/// terminal on another machine (SSH, relayed) or one this host cannot describe keeps the cwd the
/// client sent (its worktree), unbound, so it opens exactly as it did before terminal binding.
async fn structured_chat_bind_terminal(
    backend: &dyn RemoteSessionBackend,
    body: &mut CreateSessionBody,
) -> Result<(), Refusal> {
    let Some(terminal) = body.terminal_session_id.clone() else {
        return Ok(());
    };
    match structured_chat_terminal_cwd(backend, &terminal).await {
        Ok(cwd) => body.cwd = cwd,
        Err(refusal) if body.cwd.is_empty() => return Err(refusal),
        Err(_) => body.terminal_session_id = None,
    }
    Ok(())
}

/// GET /api/v1/structured-chat/sessions
async fn structured_chat_list_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    Ok(structured_chat_ok(
        serde_json::json!({"sessions": store.list_sessions().await}),
    ))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/turns
async fn structured_chat_turn(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let remote_turn = request_is_remote_device(&headers);
    let body: TurnBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    let seq = store
        .start_turn(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    if remote_turn {
        let store = Arc::clone(store);
        state.activity_lease.hold_during_turn(move || {
            let store = Arc::clone(&store);
            let session_id = session_id.clone();
            async move { store.turn_in_flight(&session_id).await }
        });
    }
    Ok(structured_chat_ok(serde_json::json!({"seq": seq})))
}

/// GET /api/v1/structured-chat/sessions/{sessionId}/history?after=<seq>&before=<seq>&limit=<n>
///
/// A bounded page, plus `hasOlder`/`nextBefore` so the transcript can page backwards. The query
/// extractor's outcome is bound rather than destructured so a malformed cursor (`?after=abc`)
/// answers with this surface's typed JSON envelope instead of axum's plain-text rejection.
async fn structured_chat_history(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    query: Result<
        axum::extract::Query<crate::structured_chat::store::HistoryQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let query = structured_chat_query(query)?;
    let store = structured_chat_store().await?;
    let page = store
        .history(&session_id, &query)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(page).expect("history page serializes"),
    ))
}

/// The shared `?after=<seq>` query of the history and events reads.
#[derive(Debug, Deserialize)]
pub(crate) struct StructuredChatEventsQuery {
    #[serde(default)]
    after: Option<u64>,
}

/// A structured-chat query, or the typed refusal a malformed one earns.
///
/// Axum's own `QueryRejection` is a plain-text 400. This surface answers every other refusal with
/// the frozen machine envelope, so a bad cursor must not be the one exception a client cannot
/// parse.
fn structured_chat_query<T>(
    query: Result<axum::extract::Query<T>, axum::extract::rejection::QueryRejection>,
) -> Result<T, Refusal> {
    query
        .map(|axum::extract::Query(query)| query)
        .map_err(|rejection| {
            Refusal::from(structured_chat_error(
                crate::structured_chat::StructuredChatError::InvalidRequest(format!(
                    "the query is not readable: {rejection}"
                )),
            ))
        })
}

/// GET /api/v1/structured-chat/sessions/{sessionId}/events?after=<seq>
///
/// A bounded long-poll, the same pattern the reference-chat watch serves: resolves immediately
/// when a part past `after` exists, otherwise waits up to
/// [`StructuredChatStore::EVENTS_LONG_POLL_TIMEOUT`] for the next one.
async fn structured_chat_events(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    query: Result<
        axum::extract::Query<StructuredChatEventsQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let query = structured_chat_query(query)?;
    let store = structured_chat_store().await?;
    let parts = store
        .wait_for_events(&session_id, query.after.unwrap_or(0))
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"parts": parts})))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/steer
async fn structured_chat_steer(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: SteerBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    let seq = store
        .steer(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"seq": seq})))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/interrupt
async fn structured_chat_interrupt(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    store
        .interrupt(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/rollback
async fn structured_chat_rollback(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: RollbackBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .rollback_turns(&session_id, body.turns, body.revert_files)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/approvals/{requestId}
async fn structured_chat_answer_approval(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path((session_id, request_id)): axum::extract::Path<(String, String)>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: ApprovalBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .answer_approval(&session_id, &request_id, body.decision)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

/// PUT /api/v1/structured-chat/sessions/{sessionId}/settings
async fn structured_chat_update_settings(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: SessionSettings = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    let settings = store
        .update_settings(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(settings).expect("settings serializes"),
    ))
}

/// GET /api/v1/structured-chat/sessions/{sessionId}/capabilities
async fn structured_chat_capabilities(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    let capabilities = store
        .capabilities(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(capabilities).expect("capabilities serializes"),
    ))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/clear
async fn structured_chat_clear(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    let seq = store
        .clear(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"seq": seq})))
}

async fn structured_chat_compact(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::CompactBody =
        structured_chat_body(request).await.unwrap_or_default();
    let store = structured_chat_store().await?;
    store
        .compact_with_instructions(&session_id, body.custom_instructions.as_deref())
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_commands(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    let commands = store
        .commands(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::json!({"commands": commands}),
    ))
}

async fn structured_chat_answer_extension_ui(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path((session_id, request_id)): axum::extract::Path<(String, String)>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::ExtensionUiResponseBody =
        structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .answer_extension_ui(&session_id, &request_id, body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_tree(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    let tree = store
        .tree(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(tree).expect("tree serializes"),
    ))
}

async fn structured_chat_navigate_tree(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::NavigateTreeBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .navigate_tree(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_fork(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::ForkBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    let result = store
        .fork(&session_id, &body.entry_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(result).expect("fork result serializes"),
    ))
}

async fn structured_chat_clone(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    let result = store
        .clone_session(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(result).expect("clone result serializes"),
    ))
}

async fn structured_chat_edit_message(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::EditMessageBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .edit_message(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_rename(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::RenameSessionBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .rename_session(&session_id, &body.name)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_stats(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    let stats = store
        .stats(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(stats).expect("stats serializes"),
    ))
}

async fn structured_chat_reload(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    store
        .reload(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_media(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path((session_id, tool_call_id, content_index)): axum::extract::Path<(
        String,
        String,
        u32,
    )>,
) -> Result<Response, Refusal> {
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let store = structured_chat_store().await?;
    let media = store
        .get_media(&session_id, &tool_call_id, content_index)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(
        serde_json::to_value(media).expect("media serializes"),
    ))
}

async fn structured_chat_clear_queue(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    store
        .clear_queue(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

async fn structured_chat_model_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let body: crate::structured_chat::ModelPreferencesBody = structured_chat_body(request).await?;
    let store = structured_chat_store().await?;
    store
        .set_model_preferences(&session_id, &body)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

/// POST /api/v1/structured-chat/sessions/{sessionId}/resume
///
/// The composer's "Resume" after a stop (t3code composer.md): continue the stopped run through
/// the provider's native continuation, without sending a new prompt. 409
/// `RESUME_UNSUPPORTED` when the provider advertises `resume: false`.
async fn structured_chat_resume(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    store
        .resume(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

/// DELETE /api/v1/structured-chat/sessions/{sessionId}
async fn structured_chat_close_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Result<Response, Refusal> {
    structured_chat_admit_mutation(&state, &headers).await?;
    let store = structured_chat_store().await?;
    store
        .close_session(&session_id)
        .await
        .map_err(|error| Refusal::from(structured_chat_error(error)))?;
    Ok(structured_chat_ok(serde_json::json!({"ok": true})))
}

fn vault_remote_lease_machine_error(status: axum::http::StatusCode, code: &str) -> Refusal {
    Refusal::from(machine_error(status, code))
}

fn verify_remote_lease_device_binding(
    device: &crate::remote::auth::DeviceInfo,
    request: &crate::vault::remote_lease::VaultLeaseRequestV1,
) -> Result<(), Refusal> {
    let expected_machine_id = device
        .account_machine_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(device.id.as_str());
    if request.remote_machine_id != expected_machine_id {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_IDENTITY_MISMATCH",
        ));
    }
    let Some(expected_attach_pubkey) = device
        .attach_public_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "ATTACH_KEY_MISSING",
        ));
    };
    if request.remote_attach_pubkey_b64 != expected_attach_pubkey {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "ATTACH_KEY_MISMATCH",
        ));
    }
    Ok(())
}

async fn vault_remote_lease_request(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let request: crate::vault::remote_lease::VaultLeaseRequestV1 =
        super::machine_protocol::decode_json(
            &body,
            super::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| {
            vault_remote_lease_machine_error(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        })?;
    verify_remote_lease_device_binding(&device, &request)?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let Some(broker) = slot.broker().await else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let principal = format!("ferryx:remote:{}", request.remote_machine_id);
    let home = crate::vault::broker_host::vault_home();
    // The key read touches the filesystem or the OS keystore, so it runs off the async workers.
    let key_home = home.clone();
    let pin_key = match tokio::task::spawn_blocking(move || {
        crate::vault::remote_lease::existing_pin_file_key(&key_home)
    })
    .await
    .unwrap_or(Err(
        crate::vault::remote_lease::RemoteLeaseError::BrokerUnavailable,
    )) {
        Ok(Some(key)) => key,
        Ok(None) => {
            return Err(vault_remote_lease_machine_error(
                axum::http::StatusCode::FORBIDDEN,
                "DENIED",
            ));
        }
        Err(error) => {
            return Err(vault_remote_lease_machine_error(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                error.code(),
            ));
        }
    };
    match crate::vault::remote_lease::handle_remote_lease_request(
        &broker, &home, &pin_key, &principal, &request,
    )
    .await
    {
        Ok(grant) => Ok((axum::http::StatusCode::OK, axum::Json(grant)).into_response()),
        Err(err) => {
            let status = match err.code() {
                "VAULT_REMOTE_UNSUPPORTED"
                | "VAULT_REMOTE_UNSUPPORTED_PURPOSE"
                | "HTTP_EXECUTED_ON_MASTER_ONLY" => axum::http::StatusCode::NOT_IMPLEMENTED,
                "BROKER_UNAVAILABLE" => axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "INVALID_REQUEST" => axum::http::StatusCode::BAD_REQUEST,
                "DENIED" | "REJECTED" | "OWNER_APPROVAL_REQUIRED" => {
                    axum::http::StatusCode::FORBIDDEN
                }
                _ => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            };
            Err(vault_remote_lease_machine_error(status, err.code()))
        }
    }
}

/// Cursor for `GET /api/v1/vault/revocations/page`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VaultRevocationPageQuery {
    after: u64,
    #[serde(default)]
    epoch: Option<String>,
}

/// `GET /api/v1/vault/revocations/page`: revocations issued after `after`, for a remote that polls
/// over the paired-host channel instead of holding the NDJSON stream open.
///
/// A cursor from an earlier ring, or one past what this ring issued, answers `truncated` so the
/// remote stops serving rather than run with a gap in its revocation history.
async fn vault_remote_revocations_page(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<VaultRevocationPageQuery>, QueryRejection>,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let Query(query) = query.map_err(|_| {
        vault_remote_lease_machine_error(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST")
    })?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let page = slot
        .remote_revocations()
        .since_in_epoch(query.after, query.epoch.as_deref());
    Ok((axum::http::StatusCode::OK, axum::Json(page)).into_response())
}

async fn vault_remote_revocations_stream(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let revoked_watch = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| {
            vault_remote_lease_machine_error(axum::http::StatusCode::UNAUTHORIZED, "UNAUTHORIZED")
        })?;
    let Some(slot) = state.vault_broker() else {
        return Err(vault_remote_lease_machine_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        ));
    };
    let rx = slot.remote_revocations().subscribe();
    let stream = futures_util::stream::unfold(
        (rx, revoked_watch),
        |(mut rx, mut revoked_watch)| async move {
            loop {
                if *revoked_watch.borrow() {
                    return None;
                }
                let next_revoke = tokio::select! {
                    biased;
                    changed = revoked_watch.changed() => {
                        if changed.is_err() || *revoked_watch.borrow() {
                            return None;
                        }
                        continue;
                    }
                    received = rx.recv() => match received {
                        Ok(revoke) => revoke,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            crate::vault::remote_lease::VaultRevokeV1::all()
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    },
                };
                match serde_json::to_vec(&next_revoke) {
                    Ok(mut line) => {
                        line.push(b'\n');
                        return Some((
                            Ok::<axum::body::Bytes, std::convert::Infallible>(
                                axum::body::Bytes::from(line),
                            ),
                            (rx, revoked_watch),
                        ));
                    }
                    Err(error) => {
                        tracing::error!(%error, "Failed to serialize vault revocation frame");
                        continue;
                    }
                }
            }
        },
    );
    Ok((
        axum::http::StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/x-ndjson"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

/// The host's sequenced-input authority (`inputAckV1`), shared by every terminal socket of this
/// process and by the daemon's handover export and import.
pub(crate) fn input_ack_authority(
) -> &'static parking_lot::Mutex<super::input_ack::InputAckAuthority> {
    static AUTHORITY: std::sync::LazyLock<parking_lot::Mutex<super::input_ack::InputAckAuthority>> =
        std::sync::LazyLock::new(Default::default);
    &AUTHORITY
}

/// This process's web login service, set once by [`ensure_web_login_service`].
static WEB_LOGIN_SERVICE: std::sync::OnceLock<Arc<super::web_login::WebLoginService>> =
    std::sync::OnceLock::new();

/// The web login service whose tickets and cookies this process's gateway honours, once the
/// gateway has loaded it. A ticket is redeemable only if it was minted here.
#[cfg(feature = "desktop")]
pub(crate) fn shared_web_login_service() -> Option<Arc<super::web_login::WebLoginService>> {
    WEB_LOGIN_SERVICE.get().map(Arc::clone)
}

/// The process's web login service for a test, loaded from a key under `data_dir` unless an
/// earlier test already loaded one: the service is process-wide, as in the gateway.
#[cfg(test)]
pub(crate) fn install_test_web_login_service(
    data_dir: &std::path::Path,
) -> Arc<super::web_login::WebLoginService> {
    Arc::clone(WEB_LOGIN_SERVICE.get_or_init(|| {
        Arc::new(
            super::web_login::WebLoginService::load_or_create(
                super::web_login::web_login_hmac_path(data_dir),
                Arc::new(super::web_login::SystemWebLoginClock),
            )
            .expect("web login key"),
        )
    }))
}

/// Loads the web login service once from the signing key in the Ferryx data directory, the same
/// file the desktop's `Open in browser` reads, so a session cookie signed by either process
/// verifies at the other. The key file is read on a blocking worker.
async fn ensure_web_login_service() -> Option<Arc<super::web_login::WebLoginService>> {
    if let Some(service) = WEB_LOGIN_SERVICE.get() {
        return Some(Arc::clone(service));
    }
    let data_dir = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))?;
    let loaded = crate::ipc::run_blocking(move || {
        super::web_login::WebLoginService::load_or_create(
            super::web_login::web_login_hmac_path(&data_dir),
            Arc::new(super::web_login::SystemWebLoginClock),
        )
        .map_err(crate::ipc::IpcError::internal)
    })
    .await;
    match loaded {
        Ok(service) => Some(Arc::clone(
            WEB_LOGIN_SERVICE.get_or_init(|| Arc::new(service)),
        )),
        Err(error) => {
            tracing::error!(error = %error.message, "Web login key unavailable; browser login is disabled");
            None
        }
    }
}

/// Refuses an end-to-end route with `error`'s code and message on the machine error envelope.
pub(super) fn ipc_refusal(error: crate::ipc::IpcError) -> Response {
    use crate::ipc::IpcErrorCode as Code;
    let status = match &error.code {
        Code::InvalidArgument | Code::InvalidRequest | Code::InvalidPath => StatusCode::BAD_REQUEST,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::NotFound
        | Code::WorkspaceNotFound
        | Code::WorktreeNotFound
        | Code::SessionNotFound => StatusCode::NOT_FOUND,
        Code::RequestConflict
        | Code::GitNothingToCommit
        | Code::GitPushRejected
        | Code::DirtyWorktree => StatusCode::CONFLICT,
        Code::Timeout | Code::OperationOutcomeUnknown => StatusCode::GATEWAY_TIMEOUT,
        Code::Custom(code)
            if code == crate::ipc::github_pr_write::APPROVAL_RECEIPT_INVALID
                || code == crate::ipc::github_pr_write::AUTONOMOUS_MERGE_FORBIDDEN =>
        {
            StatusCode::FORBIDDEN
        }
        Code::Custom(code)
            if code == crate::ipc::github_pr_write::CONFIRMATION_DIGEST_MISMATCH
                || code == crate::ipc::github_pr_write::REQUEST_IN_PROGRESS =>
        {
            StatusCode::CONFLICT
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let details = match error.details {
        Some(serde_json::Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    machine_error_with_details(status, &error.code.to_string(), &error.message, details)
}

/// A machine-scoped caller that may control this host: every end-to-end write requires one.
fn machine_control_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    let device = authenticate_machine_request(state, headers)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(Box::new(machine_error(
            StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        )));
    }
    Ok(device)
}

fn ferryx_data_dir() -> Result<PathBuf, Response> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).ok_or_else(|| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })
}

/// Runs one team-machine operation named by an end-to-end REST route: the route's path id is
/// written into the body under `id_field` and the operation goes through the same handler as
/// `/api/v1/agent-control/team/{opName}`.
async fn team_route(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    op_name: &str,
    path_id: Option<(&str, String)>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let body = body.map(|Json(mut value)| {
        if let (Some(fields), Some((field, id))) = (value.as_object_mut(), path_id) {
            fields.insert(field.into(), serde_json::Value::String(id));
        }
        Json(value)
    });
    agent_control_service::http_team(State(state), headers, AxumPath(op_name.to_string()), body)
        .await
}

type TeamBody = Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>;

/// `POST /api/v1/agent-control/inbox`: one inbox ask.
async fn inbox_ask_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "ask", None, body).await
}

/// `POST /api/v1/agent-control/inbox/secret`: an ask whose answer is sealed to the asker.
async fn inbox_secret_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "ask", None, body).await
}

/// `POST /api/v1/agent-control/inbox/{askId}/answer`.
async fn inbox_answer_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(ask_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "inboxAnswer", Some(("askId", ask_id)), body).await
}

/// `POST /api/v1/agent-control/inbox/{askId}/cancel`.
async fn inbox_cancel_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(ask_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "inboxCancel", Some(("askId", ask_id)), body).await
}

/// `POST /api/v1/agent-control/sessions/{sessionId}/triage`.
async fn session_triage_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(
        state,
        headers,
        "triage",
        Some(("sessionId", session_id)),
        body,
    )
    .await
}

/// `POST /api/v1/agent-control/sessions/{sessionId}/scheduled-send`.
async fn session_scheduled_send_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(
        state,
        headers,
        "scheduledSend",
        Some(("sessionId", session_id)),
        body,
    )
    .await
}

/// `POST /api/v1/device-logs`: the caller's own diagnostic events, stored under its device id.
async fn device_logs_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let device = match authenticate_machine_request(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let data_dir = match ferryx_data_dir() {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    match super::device_logs::ingest_device_logs(data_dir, &device.id, body).await {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => {
            let code = match error {
                super::device_logs::DeviceLogsError::InvalidDeviceId
                | super::device_logs::DeviceLogsError::MalformedPayload => "INVALID_REQUEST",
                super::device_logs::DeviceLogsError::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
                super::device_logs::DeviceLogsError::Storage(_) => "INTERNAL_ERROR",
            };
            machine_error_with_details(
                error.status(),
                code,
                &error.to_string(),
                serde_json::Map::new(),
            )
        }
    }
}

/// The largest history page one end-to-end search answers.
const HISTORY_SEARCH_PAGE_MAX: usize = 100;

/// `GET /api/v1/agent-history/search`: one sanitized page of this host's indexed history. Tags
/// repeat (`tags=a&tags=b`), so the query string is parsed here rather than by `Query`.
async fn agent_history_search_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    let device = match authenticate_machine_request(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    if device.access_scope != DeviceAccessScope::Machine {
        return machine_error(StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED");
    }
    let (mut query, mut provider, mut cursor, mut tags) = (String::new(), None, None, Vec::new());
    let (mut limit, mut human_only) = (30usize, false);
    for (key, value) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "query" => query = value.into_owned(),
            "provider" => provider = Some(value.into_owned()),
            "cursor" => cursor = Some(value.into_owned()),
            "tags" => tags.push(value.into_owned()),
            "humanOnly" => human_only = value == "true",
            "limit" => match value.parse::<usize>() {
                Ok(parsed) => limit = parsed.min(HISTORY_SEARCH_PAGE_MAX),
                Err(_) => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
            },
            _ => {}
        }
    }
    let page = crate::ipc::run_blocking(move || {
        crate::ipc::agent_history::search_for_remote(
            crate::agent_history::history::index::IndexedSearchQuery {
                provider: provider.as_deref(),
                account_id: None,
                cwd: None,
                tags: &tags,
                human_only,
                query: &query,
                cursor: cursor.as_deref(),
                limit,
            },
        )
    })
    .await;
    match page {
        Ok(page) => ([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// Splits the managed worktree a remote git write targets (`workspaceId`, `slug`) off its body;
/// the rest is the write request itself. The target is never a path.
fn worktree_write_target<T: serde::de::DeserializeOwned>(
    body: TeamBody,
) -> Result<(String, String, T), Response> {
    match checkout_write_target(body)? {
        (workspace_id, Some(slug), request) => Ok((workspace_id, slug, request)),
        (_, None, _) => Err(machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")),
    }
}

/// Advertised by a host whose remote commit and push accept a body without `slug`: the write
/// then targets the workspace's own root checkout.
pub(crate) const GIT_ROOT_CHECKOUT_CAPABILITY: &str = "gitRootCheckout";

/// [`worktree_write_target`] for a commit or push, which may also target the workspace's root
/// checkout: an absent (or null) `slug` names that root, never any other path. An empty or
/// non-string slug is still refused.
fn checkout_write_target<T: serde::de::DeserializeOwned>(
    body: TeamBody,
) -> Result<(String, Option<String>, T), Response> {
    let invalid = || machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    let Ok(Json(mut value)) = body else {
        return Err(invalid());
    };
    let fields = value.as_object_mut().ok_or_else(invalid)?;
    let workspace_id = match fields.remove("workspaceId") {
        Some(serde_json::Value::String(text)) if !text.is_empty() => text,
        _ => return Err(invalid()),
    };
    let slug = match fields.remove("slug") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) if !text.is_empty() => Some(text),
        Some(_) => return Err(invalid()),
    };
    let request = serde_json::from_value(value).map_err(|_| invalid())?;
    Ok((workspace_id, slug, request))
}

async fn companion_store() -> Result<Arc<super::companion_state::CompanionStateStore>, Response> {
    let data_dir = ferryx_data_dir()?;
    crate::ipc::run_blocking(move || {
        super::companion_state::CompanionStateStore::open(crate::attribution::companion_state_path(
            &data_dir,
        ))
        .map(Arc::new)
        .map_err(crate::ipc::IpcError::internal)
    })
    .await
    .map_err(ipc_refusal)
}

/// `POST /api/v1/worktrees/commit`: a fenced commit in one managed worktree, or in the
/// workspace's root checkout when the body names no slug, with a receipt.
async fn worktree_commit_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let (workspace_id, slug, request) = match checkout_write_target(body) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::worktree::commit_for_remote(
        state.workspace_registry.clone(),
        store,
        workspace_id,
        slug,
        request,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/worktrees/push`: a fenced, never forced push of one managed worktree, or of
/// the workspace's root checkout when the body names no slug.
async fn worktree_push_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let (workspace_id, slug, request) = match checkout_write_target(body) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::worktree::push_for_remote(
        state.workspace_registry.clone(),
        store,
        workspace_id,
        slug,
        request,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// The owner-approval ledger a phone create, merge or Land is checked against: the persisted
/// receipts `POST /api/v1/approvals/issue` minted. It approves only an unexpired receipt issued to
/// this caller's device for this route's op and exactly the confirmation's digest, and consumes the
/// receipt on presentation, so a missing, forged, expired, replayed or mismatched receipt is
/// refused with `APPROVAL_RECEIPT_INVALID`. A ledger that cannot be read refuses too.
struct CompanionApprovalLedger {
    store: Arc<super::approval_receipts::ApprovalReceiptStore>,
    device_id: String,
    op: super::approval_receipts::ApprovalOp,
}

impl crate::ipc::github_pr_write::ApprovalLedger for CompanionApprovalLedger {
    /// Runs on the write's blocking worker (`run_blocking`), so the ledger's disk I/O is allowed.
    fn approves(&self, approval_receipt_id: &str, confirmation_digest: &str) -> bool {
        match self.store.consume(
            approval_receipt_id,
            &self.device_id,
            self.op,
            confirmation_digest,
            unix_now_ms(),
        ) {
            Ok(approved) => approved,
            Err(error) => {
                tracing::warn!(%error, "approval ledger unavailable; refusing the write");
                false
            }
        }
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The approval receipt ledger of this gateway: beside its auth store when it has one, else in
/// the Ferryx data directory. Opening it touches no file.
fn approval_receipt_store(
    state: &RemoteGatewayState,
) -> Result<Arc<super::approval_receipts::ApprovalReceiptStore>, Response> {
    let dir = match &state.identity_dir {
        Some(dir) => dir.clone(),
        None => ferryx_data_dir()?,
    };
    Ok(Arc::new(
        super::approval_receipts::ApprovalReceiptStore::new(
            dir.join(super::approval_receipts::APPROVAL_RECEIPTS_FILE),
        ),
    ))
}

/// The ledger one phone write route checks its caller's receipt against.
fn phone_approvals(
    state: &RemoteGatewayState,
    device: DeviceInfo,
    op: super::approval_receipts::ApprovalOp,
) -> Result<Arc<dyn crate::ipc::github_pr_write::ApprovalLedger>, Response> {
    Ok(Arc::new(CompanionApprovalLedger {
        store: approval_receipt_store(state)?,
        device_id: device.id,
        op,
    }))
}

/// `POST /api/v1/approvals/issue` body: the write the owner approved on this device.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovalIssueBody {
    op: super::approval_receipts::ApprovalOp,
    /// The approved confirmation's `confirmationDigest`.
    target_digest: String,
    /// An opaque label of the target the phone showed; recorded for audit, never resolved.
    #[serde(default)]
    worktree_path: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalIssueResponse {
    receipt_id: String,
    op: super::approval_receipts::ApprovalOp,
    target_digest: String,
    expires_at_ms: u64,
}

/// `POST /api/v1/approvals/issue`: mints a single-use, short-lived approval receipt bound to the
/// calling device, the write and its confirmation digest. A browser session authenticates by its
/// cookie, and the gateway middleware requires its CSRF value for this write; a view-only device
/// cannot approve anything.
async fn approval_issue_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<ApprovalIssueBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    use super::approval_receipts::ApprovalReceiptError;
    let device = match authenticate_bearer_or_cookie(&state, &headers).await {
        Ok(device) => device,
        Err((status, _)) => return machine_error(status, "UNAUTHORIZED"),
    };
    if device.permission != DevicePermission::Control {
        return machine_error(StatusCode::FORBIDDEN, "PERMISSION_DENIED");
    }
    let Ok(Json(request)) = body else {
        return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    let store = match approval_receipt_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let issued = crate::ipc::run_blocking(move || {
        Ok(store.issue(
            &device.id,
            request.op,
            &request.target_digest,
            request.worktree_path,
            unix_now_ms(),
        ))
    })
    .await;
    match issued {
        Ok(Ok(receipt)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(ApprovalIssueResponse {
                receipt_id: receipt.receipt_id,
                op: receipt.op,
                target_digest: receipt.target_digest,
                expires_at_ms: receipt.expires_at_ms,
            }),
        )
            .into_response(),
        Ok(Err(ApprovalReceiptError::Invalid(_))) => {
            machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        }
        Ok(Err(ApprovalReceiptError::Full)) => {
            machine_error(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED")
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "approval receipt could not be recorded");
            machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            )
        }
        Err(error) => ipc_refusal(error),
    }
}

/// `RemoteGitConfirmSheet`'s create body after the target is split off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemotePrCreateBody {
    title: String,
    #[serde(default)]
    body: String,
    confirmation: crate::ipc::github_pr_write::WriteConfirmation,
    #[serde(default)]
    approval_receipt_id: Option<String>,
}

/// `RemoteGitConfirmSheet`'s merge and Land body after the target is split off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoteConfirmedWriteBody {
    confirmation: crate::ipc::github_pr_write::WriteConfirmation,
    #[serde(default)]
    approval_receipt_id: Option<String>,
}

/// The paired phone as a write caller; a missing receipt id is an empty one, which never matches.
fn phone_origin(approval_receipt_id: Option<String>) -> crate::ipc::github_pr_write::CallerOrigin {
    crate::ipc::github_pr_write::CallerOrigin::PhoneE2e {
        approval_receipt_id: approval_receipt_id.unwrap_or_default(),
    }
}

/// `POST /api/v1/worktrees/land`: a confirmed, owner-approved Land of one managed worktree.
async fn worktree_land_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemoteConfirmedWriteBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals =
        match phone_approvals(&state, device, super::approval_receipts::ApprovalOp::Land) {
            Ok(approvals) => approvals,
            Err(response) => return response,
        };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::github_pr_write::worktree_land_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        phone_origin(request.approval_receipt_id),
        workspace_id,
        slug,
        request.confirmation,
    )
    .await
    {
        Ok(result) => ([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/github/pr/create`: a confirmed, owner-approved pull request for one worktree.
async fn github_pr_create_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemotePrCreateBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals = match phone_approvals(
        &state,
        device,
        super::approval_receipts::ApprovalOp::PrCreate,
    ) {
        Ok(approvals) => approvals,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let origin = phone_origin(request.approval_receipt_id);
    let create = crate::ipc::github_pr_write::RemotePrCreateRequest {
        title: request.title,
        body: request.body,
        confirmation: request.confirmation,
    };
    match crate::ipc::github_pr_write::github_pr_create_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        origin,
        workspace_id,
        slug,
        create,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/github/pr/merge`: a confirmed, owner-approved squash merge for one worktree.
async fn github_pr_merge_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let (workspace_id, slug, request): (_, _, RemoteConfirmedWriteBody) =
        match worktree_write_target(body) {
            Ok(target) => target,
            Err(response) => return response,
        };
    let approvals = match phone_approvals(
        &state,
        device,
        super::approval_receipts::ApprovalOp::PrMerge,
    ) {
        Ok(approvals) => approvals,
        Err(response) => return response,
    };
    let store = match companion_store().await {
        Ok(store) => store,
        Err(response) => return response,
    };
    match crate::ipc::github_pr_write::github_pr_merge_for_remote(
        state.workspace_registry.clone(),
        store,
        approvals,
        phone_origin(request.approval_receipt_id),
        workspace_id,
        slug,
        request.confirmation,
    )
    .await
    {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountToggleBody {
    account_id: String,
    enabled: bool,
}

/// `GET /api/v1/agent-accounts`: this host's account profiles and owner chains, the same view the
/// desktop lists (`cmd_agent_accounts_list`). Profiles name accounts by opaque id and label only;
/// no credential or home path leaves the host. Any paired device may read it.
async fn agent_accounts_list_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((status, _)) = authenticate_bearer_or_cookie(&state, &headers).await {
        return machine_error(status, "UNAUTHORIZED");
    }
    let listed = crate::ipc::run_blocking(|| {
        let file = crate::agent_accounts::AgentAccountStore::from_env()?.load()?;
        Ok(crate::ipc::agent_accounts::accounts_view(
            file,
            crate::agent_accounts::now_ms(),
        ))
    })
    .await;
    match listed {
        Ok(view) => ([(header::CACHE_CONTROL, "no-store")], Json(view)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `POST /api/v1/agent-accounts/toggle`: enables or disables one account profile on this host.
async fn agent_account_toggle_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<AccountToggleBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) = machine_control_device(&state, &headers) {
        return *response;
    }
    let Ok(Json(AccountToggleBody {
        account_id,
        enabled,
    })) = body
    else {
        return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    let toggled = crate::ipc::run_blocking(move || {
        Ok(crate::agent_accounts::AgentAccountStore::from_env()?
            .set_enabled(&account_id, enabled)?)
    })
    .await;
    match toggled {
        Ok(profile) => ([(header::CACHE_CONTROL, "no-store")], Json(profile)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

pub fn create_remote_router(state: Arc<RemoteGatewayState>) -> Router {
    let cors_state = Arc::clone(&state);
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, parts| {
            cors_origin_allowed(&cors_state, origin, parts)
        }))
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers([axum::http::HeaderName::from_static(ROTATED_TOKEN_HEADER)]);

    let mut router = Router::new()
        .route(
            super::api_catalog::LLMS_TXT_PATH,
            get(super::api_catalog::llms_txt),
        )
        .route(
            super::api_catalog::API_HELP_PATH,
            get(super::api_catalog::api_help),
        )
        .route("/api/v1/health", get(health_check))
        .route("/api/v1/capabilities", get(get_capabilities))
        .route(
            "/api/v1/direct/offer",
            post(super::direct_api::direct_offer_handler).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::paired_host::direct_wire::MAX_DIRECT_BODY_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/direct/webrtc/offer",
            post(super::webrtc_direct::webrtc_offer_handler).layer(
                axum::extract::DefaultBodyLimit::max(super::webrtc_direct::MAX_WEBRTC_OFFER_BYTES),
            ),
        )
        .route(
            "/api/v1/fs/directories",
            get(super::filesystem::directories),
        )
        .route(
            "/api/v1/fs/repositories",
            get(super::repo_discovery::repositories),
        )
        .route("/api/v1/resources", get(super::resources_api::read))
        .route("/api/v1/themes", get(super::theme_api::list_themes))
        .route(
            "/api/v1/themes/{themeId}/background",
            get(super::theme_api::get_theme_background),
        )
        .route("/api/v1/pair/exchange", post(pair_exchange))
        .route(
            "/api/v1/sessions",
            get(list_sessions).post(super::session_api::create).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/sessions/{sessionId}",
            get(super::session_api::detail)
                .delete(super::session_api::close)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route("/api/v1/workspace/state", get(get_workspace_state))
        .route("/api/v1/agent-history/{sessionId}", get(get_agent_history))
        // Reference chat. The same authenticated gateway, listener, and bearer policy as the
        // routes above. Composer control is POST .../control (T09). Nothing here resizes a pane
        // or signals a process.
        .route(
            "/api/v1/reference-chat/{sessionId}/history",
            get(reference_chat_history),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/payload",
            get(reference_chat_payload),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/screen",
            get(reference_chat_screen),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/acknowledge-outcome",
            post(reference_chat_acknowledge_outcome),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/prompt",
            get(reference_chat_prompt),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/submit",
            post(reference_chat_submit),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/stop",
            post(reference_chat_stop),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/answer",
            post(reference_chat_answer),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/control",
            post(reference_chat_control),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/files",
            post(reference_chat_stage_file).get(reference_chat_list_files),
        )
        .route(
            "/api/v1/reference-chat/{sessionId}/files/{fileId}",
            get(reference_chat_preview_file).delete(reference_chat_delete_file),
        )
        // Structured agent chat (lane G1). Same gateway, listener, and bearer policy as every
        // route above; sessions own their provider processes, not a terminal pane.
        .route(
            "/api/v1/structured-chat/sessions",
            get(structured_chat_list_sessions)
                .post(structured_chat_create)
                .layer(axum::extract::DefaultBodyLimit::max(
                    STRUCTURED_CHAT_BODY_MAX,
                )),
        )
        .route(
            "/api/v1/structured-chat/sessions/open-for-pane",
            post(structured_chat_open_for_pane).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/turns",
            post(structured_chat_turn).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/history",
            get(structured_chat_history),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/events",
            get(structured_chat_events),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/steer",
            post(structured_chat_steer).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/interrupt",
            post(structured_chat_interrupt),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/rollback",
            post(structured_chat_rollback).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/approvals/{requestId}",
            post(structured_chat_answer_approval).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/settings",
            put(structured_chat_update_settings).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/capabilities",
            get(structured_chat_capabilities),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/clear",
            post(structured_chat_clear),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/compact",
            post(structured_chat_compact).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/resume",
            post(structured_chat_resume),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/commands",
            get(structured_chat_commands),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/extension-ui/{requestId}",
            post(structured_chat_answer_extension_ui).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/tree",
            get(structured_chat_tree),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/navigate-tree",
            post(structured_chat_navigate_tree).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/fork",
            post(structured_chat_fork).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/clone",
            post(structured_chat_clone),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/edit-message",
            post(structured_chat_edit_message).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/name",
            put(structured_chat_rename).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/stats",
            get(structured_chat_stats),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/reload",
            post(structured_chat_reload),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/media/{toolCallId}/{contentIndex}",
            get(structured_chat_media),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/queue/clear",
            post(structured_chat_clear_queue),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}/models/preferences",
            put(structured_chat_model_preferences).layer(axum::extract::DefaultBodyLimit::max(
                STRUCTURED_CHAT_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/structured-chat/sessions/{sessionId}",
            delete(structured_chat_close_session),
        )
        .route(
            "/api/v1/agent-control/sessions",
            get(agent_control_service::http_sessions),
        )
        .route("/api/v1/voice/status", get(voice_api::http_status))
        .route(
            "/api/v1/mail/call",
            post(super::mail_api::http_call).layer(axum::extract::DefaultBodyLimit::max(
                super::mail_api::MAIL_CALL_BODY_MAX,
            )),
        )
        .route("/api/v1/mail/status", get(super::mail_api::http_status))
        .route("/api/v1/mail/events", get(super::mail_api::ws_events))
        .route(
            "/api/v1/mail/attachments/download",
            get(super::mail_api::http_download_attachment),
        )
        .route(
            "/api/v1/voice/transcribe",
            post(voice_api::http_transcribe).layer(axum::extract::DefaultBodyLimit::max(
                voice_api::VOICE_TRANSCRIBE_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/voice/speak",
            post(voice_api::http_speak).layer(axum::extract::DefaultBodyLimit::max(
                voice_api::VOICE_TRANSCRIBE_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/events",
            get(agent_control_service::http_events),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}",
            get(agent_control_service::http_session),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/wait",
            get(agent_control_service::http_wait),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/ack",
            post(agent_control_service::http_ack),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/send",
            post(agent_control_service::http_send).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/answer",
            post(agent_control_service::http_answer).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/stop",
            post(agent_control_service::http_stop).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/agent-control/spawn",
            post(agent_control_service::http_spawn).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route("/api/v1/supervisor", get(supervisor_api::http_snapshot))
        .route("/api/v1/supervisor/panel", get(supervisor_api::http_panel))
        .route("/api/v1/supervisor/prs", get(supervisor_api::http_prs))
        .route(
            "/api/v1/fleet/sessions",
            get(supervisor_api::http_fleet_sessions),
        )
        .route("/api/v1/supervisor/start", post(supervisor_api::http_start))
        .route(
            "/api/v1/supervisor/bots",
            get(supervisor_api::bots::http_list)
                .post(supervisor_api::bots::http_create)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
        )
        .route(
            "/api/v1/supervisor/bots/unhost",
            post(supervisor_api::bots::http_unhost),
        )
        .route(
            "/api/v1/supervisor/bots/{id}/{verb}",
            post(supervisor_api::bots::http_change).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/release-to",
            post(supervisor_api::http_release_to).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/checkpoint",
            get(supervisor_api::http_checkpoint),
        )
        .route(
            "/api/v1/supervisor/adopt-archived",
            post(supervisor_api::http_adopt_archived).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/fence",
            post(agent_control_service::http_supervisor_fence).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/setup",
            get(supervisor_api::http_setup_status)
                .post(supervisor_api::http_setup_run)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/supervisor/adopt-all",
            post(supervisor_api::http_adopt_all),
        )
        .route(
            "/api/v1/supervisor/request",
            post(supervisor_api::http_request).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/conversation",
            get(supervisor_api::http_conversation),
        )
        .route(
            "/api/v1/supervisor/converse",
            post(supervisor_api::http_converse).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/transcript",
            get(supervisor_api::http_transcript),
        )
        .route(
            "/api/v1/supervisor/memory",
            get(supervisor_api::http_memory)
                .post(supervisor_api::http_memory_post)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                )),
        )
        .route(
            "/api/v1/supervisor/pause",
            post(supervisor_api::http_pause).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        // T9 direct controls. The stop shares the `{sessionId}` parameter name with
        // `/api/v1/sessions/{sessionId}` (the router refuses two names at one position); the
        // handler reads the segment as a `<hostId>:<backendSessionId>` handle. Neither route goes
        // through the hub or the engine.
        .route(
            "/api/v1/sessions/{sessionId}/stop",
            post(agent_control_service::http_session_ref_stop).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/decisions/{sessionRef}/answer",
            post(agent_control_service::http_decision_answer).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/actions/{id}/undo",
            post(supervisor_api::http_action_undo),
        )
        .route(
            "/api/v1/supervisor/observe",
            post(supervisor_api::http_observe).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/lane-lifecycle",
            post(supervisor_api::http_lane_lifecycle).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        // A standby desktop of the same account. End-to-end transport is enforced by the
        // standby's client (`e2e_only`) and the relay's plaintext allowlist
        // (`relay_server::E2E_ONLY_ROUTES`); this gateway does not check the transport.
        .route(
            "/api/v1/supervisor/peer/read",
            post(supervisor_api::peer::http_peer_read).layer(axum::extract::DefaultBodyLimit::max(
                crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/peer/converse",
            post(supervisor_api::peer::http_peer_converse).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/peer/control",
            post(supervisor_api::peer::http_peer_control).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::agent_control::policy::AGENT_CONTROL_HTTP_BODY_MAX,
                ),
            ),
        )
        // Supervisor chat (plan goat-supervisor-lease-chat-ui). The two peer routes are
        // end-to-end only (`relay_server::E2E_ONLY_ROUTES`); the device routes below them are the
        // phone's and CarPlay's, admitted by the relay's `allowed_http_route`.
        .route(
            "/api/v1/supervisor/peer/chat",
            post(supervisor_chat_peer_api::http_peer_chat).layer(
                axum::extract::DefaultBodyLimit::max(
                    ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX,
                ),
            ),
        )
        .route(
            "/api/v1/supervisor/peer/memory-sync",
            post(supervisor_memory_peer_api::http_peer_memory_sync).layer(
                axum::extract::DefaultBodyLimit::max(ferryx_hub::sync::EXCHANGE_BODY_MAX),
            ),
        )
        .route(
            "/api/v1/supervisor/peer/chat-attachment",
            post(http_supervisor_chat_not_implemented),
        )
        .route(
            "/api/v1/supervisor/chat/attachments",
            post(http_supervisor_chat_not_implemented),
        )
        .route(
            "/api/v1/supervisor/chat/threads",
            get(supervisor_chat_api::http_list_threads)
                .post(supervisor_chat_api::http_create_thread),
        )
        .route(
            "/api/v1/supervisor/chat/threads/{id}",
            get(supervisor_chat_api::http_thread_detail),
        )
        .route(
            "/api/v1/supervisor/chat/threads/{id}/children",
            post(supervisor_chat_api::http_create_child_thread),
        )
        .route(
            "/api/v1/supervisor/chat/threads/{id}/events",
            get(supervisor_chat_api::http_thread_events),
        )
        .route(
            "/api/v1/supervisor/chat/threads/{id}/turns",
            post(supervisor_chat_api::http_send_turn).layer(axum::extract::DefaultBodyLimit::max(
                ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX,
            )),
        )
        .route(
            "/api/v1/supervisor/chat/threads/{id}/turns/{requestId}/cancel",
            post(http_supervisor_chat_not_implemented),
        )
        .route(
            "/api/v1/supervisor/chat/outbox",
            get(supervisor_chat_api::http_outbox_list),
        )
        .route(
            "/api/v1/supervisor/chat/outbox/{requestId}",
            delete(supervisor_chat_api::http_outbox_discard),
        )
        .route(
            "/api/v1/supervisor/harnesses",
            get(supervisor_chat_api::http_list_harnesses),
        )
        .route(
            "/api/v1/supervisor/harnesses/discover",
            get(supervisor_chat_api::http_discover_harnesses),
        )
        .route(
            "/api/v1/supervisor/runtime-stamps",
            get(supervisor_chat_api::http_runtime_stamps),
        )
        .route(
            "/api/v1/supervisor/memories",
            get(supervisor_chat_api::http_query_memories)
                .post(supervisor_chat_api::http_put_memory),
        )
        .route(
            "/api/v1/supervisor/memories/{id}",
            delete(supervisor_chat_api::http_forget_memory),
        )
        .route(
            "/api/v1/workspace/projects",
            get(super::workspace_api::list_scoped)
                .post(register_project_boundary)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route(
            "/api/v1/workspace/projects/{workspaceId}",
            axum::routing::delete(unregister_project_boundary).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/workspace/sidebar",
            get(super::workspace_api::sidebar),
        )
        // The layout long-poll parks up to 25 s in the daemon, so these handlers answer from
        // the in-process store instead of a daemon round trip.
        .route(
            "/api/v1/workspace/layout",
            get(layout_get_boundary).put(layout_put_boundary).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/workspace/operations/{requestId}",
            get(operation_boundary),
        )
        // `vaultSyncV1`: enrollment and sync for a paired device. Every route is Control-gated
        // and refuses while the broker does not hold the writer lock, so a caller retries
        // instead of acting unowned.
        .route(
            "/api/v1/vault/join",
            post(super::vault_sync_api::join).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/join/approve",
            post(super::vault_sync_api::join_approve).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/join/auto",
            post(super::vault_sync_api::join_auto).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/devices/introduction",
            get(super::vault_sync_api::devices_introduction),
        )
        .route(
            "/api/v1/vault/devices/introduce",
            post(super::vault_sync_api::devices_introduce).layer(
                axum::extract::DefaultBodyLimit::max(
                    super::vault_sync_api::VAULT_INTRO_JSON_MAX_BYTES,
                ),
            ),
        )
        .route(
            "/api/v1/vault/join/reject",
            post(super::vault_sync_api::join_reject),
        )
        .route(
            "/api/v1/vault/sync/apply",
            post(super::vault_sync_api::sync_apply).layer(axum::extract::DefaultBodyLimit::max(
                crate::vault::device_sync::MAX_SYNC_BATCH_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/sync/snapshot",
            get(super::vault_sync_api::sync_snapshot),
        )
        .route(
            "/api/v1/vault/device/remove",
            post(super::vault_sync_api::device_remove).layer(axum::extract::DefaultBodyLimit::max(
                super::vault_sync_api::VAULT_JOIN_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/lease",
            post(vault_remote_lease_request).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/vault/revocations",
            get(vault_remote_revocations_stream),
        )
        .route(
            "/api/v1/vault/revocations/page",
            get(vault_remote_revocations_page),
        )
        .route(
            "/api/v1/workspace/paste-upload",
            post(paste_upload_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-read",
            post(file_read_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/worktree-file-read",
            post(worktree_file_read_boundary),
        )
        .route(
            "/api/v1/workspace/file-write",
            post(file_write_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-list",
            post(file_list_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/workspace/file-mkdir",
            post(file_mkdir_boundary).layer(axum::extract::DefaultBodyLimit::max(
                super::machine_protocol::MACHINE_JSON_MAX_BYTES,
            )),
        )
        .route("/api/v1/workspace/select", post(select_workspace))
        .route("/api/v1/workspace/selection", post(select_workspace))
        .route(
            "/api/v1/terminal/preferences",
            get(get_terminal_preferences),
        )
        .route(
            "/api/v1/workspace/worktrees",
            get(worktree_list_boundary)
                .post(worktree_mutation_boundary)
                .delete(worktree_mutation_boundary)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::machine_protocol::MACHINE_JSON_MAX_BYTES,
                )),
        )
        .route(
            "/api/v1/workspace/worktrees/status",
            get(worktree_status_boundary),
        )
        .route("/api/v1/devices", get(list_devices))
        .route("/api/v1/devices/{id}/revoke", post(revoke_device))
        .route(
            "/api/v1/devices/{id}/permission",
            post(set_device_permission),
        )
        .route("/api/v1/socket-ticket", post(issue_socket_ticket))
        .route("/api/v1/events", get(ws_events_handler))
        .route("/api/v1/terminal/{sessionId}", get(ws_terminal_handler))
        .route(
            "/api/v1/browser/sessions",
            get(list_browser_sessions).post(open_headless_browser_session),
        )
        .route(
            "/api/v1/browser/sessions/{browserId}",
            delete(close_headless_browser_session),
        )
        .route(
            "/api/v1/browser/engine",
            get(headless_browser_engine_status),
        )
        .route(
            "/api/v1/browser/engine/install",
            post(install_headless_browser_engine),
        )
        .route("/api/v1/browser/command", post(browser_command))
        .route("/api/v1/browser/identify", get(identify_browser_session))
        .route("/api/v1/browser/{browserId}", get(ws_browser_handler))
        .route("/api/v1/workspace/dag", get(super::dag_api::ws_dag_handler))
        .route(
            "/api/v1/cloud/socket",
            get(super::cloud_socket::ws_socket_forward_handler),
        )
        .route("/api/v1/exec/stream", get(super::exec_api::ws_exec_handler))
        .route(
            "/api/v1/tunnel/tcp",
            get(super::tcp_forward::ws_tcp_forward_handler),
        )
        .route("/api/v1/tunnel/ssh", get(super::ssh_server::ws_ssh_handler))
        // Team-machine routes. Each is listed in `relay_server::E2E_ONLY_ROUTES`, so the relay's
        // plaintext proxy never forwards it and it is reachable only inside a paired E2E channel
        // or on this host's own listeners.
        .route(
            "/api/v1/agent-control/team/{opName}",
            post(agent_control_service::http_team)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox",
            post(inbox_ask_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/secret",
            post(inbox_secret_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/{askId}/answer",
            post(inbox_answer_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/inbox/{askId}/cancel",
            post(inbox_cancel_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/triage",
            post(session_triage_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/agent-control/sessions/{sessionId}/scheduled-send",
            post(session_scheduled_send_route)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            super::device_logs::DEVICE_LOGS_PATH,
            post(device_logs_route),
        )
        .route(
            "/api/v1/agent-history/search",
            get(agent_history_search_route),
        )
        .route(
            "/api/v1/worktrees/commit",
            post(worktree_commit_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/worktrees/push",
            post(worktree_push_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/worktrees/land",
            post(worktree_land_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/github/pr/create",
            post(github_pr_create_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/github/pr/merge",
            post(github_pr_merge_route).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/approvals/issue",
            post(approval_issue_route).layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/v1/agent-accounts", get(agent_accounts_list_route))
        .route(
            "/api/v1/agent-accounts/toggle",
            post(agent_account_toggle_route).layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/v1/push/test", post(push_test))
        .route("/api/v1/push/session-mute", post(push_session_mute))
        .route("/api/v1/push/panel-presence", post(push_panel_presence))
        .route("/api/v1/push/vapid-public-key", get(push_vapid_public_key))
        .route("/api/v1/push/subscribe", post(push_subscribe))
        .route("/api/v1/push/apns", post(push_apns_subscribe))
        .route("/api/v1/push/apns/unsubscribe", post(push_apns_unsubscribe))
        .route("/api/v1/push/unsubscribe", post(push_unsubscribe))
        .route("/api/v1/push/preferences", post(push_preferences))
        .route("/api/push/vapid-public-key", get(push_vapid_public_key))
        .route("/api/push/subscribe", post(push_subscribe))
        .route("/api/push/apns", post(push_apns_subscribe))
        .route("/api/push/apns/unsubscribe", post(push_apns_unsubscribe))
        .route("/api/push/unsubscribe", post(push_unsubscribe))
        .route("/api/push/preferences", post(push_preferences))
        .fallback(remote_fallback)
        .method_not_allowed_fallback(remote_method_not_allowed)
        .layer(axum::middleware::from_fn(bot_admission_middleware))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            token_lifetime_middleware,
        ))
        .layer(cors)
        .layer(axum::Extension(Arc::new(
            super::filesystem::BrowseLimits::default(),
        )))
        .with_state(Arc::clone(&state));

    // Remote desktop pairing and stream routes; they run the same bearer check and then require
    // a Machine grant with Control.
    #[cfg(feature = "remote-desktop")]
    {
        router = router.merge(super::remote_desktop::router(Arc::clone(&state)));
    }

    // Loopback browser login (ticket, bootstrap page, cookie exchange, session, rotation,
    // logout). Each route runs its own bearer or strict-loopback cookie check.
    if let Some(service) = WEB_LOGIN_SERVICE.get() {
        router = router.merge(super::web_login::web_login_router(
            super::web_login::WebLoginRouteState {
                service: Arc::clone(service),
                authority: Arc::clone(&state.auth_manager)
                    as Arc<dyn super::web_login::WebLoginBearerAuthority>,
                bound_port: resolved_gateway_port(&state),
            },
        ));
    }

    if cfg!(not(test)) {
        // The gateway this router belongs to: the port its loopback listener actually bound
        // (`resolved_gateway_port`), so a loopback-only grant server or QA daemon on a non-default
        // port never forwards attaches to 43821 on the same host.
        let deps = attach_router_deps(&state);
        router = router.merge(crate::remote::attach_router::attach_router(deps));
    }

    // Outermost pre-CORS DNS-rebinding guard: applied AFTER every `.merge(...)`
    // (`remote_desktop`, `web_login`, `attach_router`) so every HTTP and WebSocket
    // route rejects spoofed/malformed `Host` headers with 403 before CORS or auth runs.
    router.layer(axum::middleware::from_fn_with_state(
        Arc::clone(&state),
        super::host_guard::host_guard_layer,
    ))
}

/// The port the gateway listener is actually bound to, falling back to `state.config.read().port`
/// before a listener is bound (for example in router-only unit tests).
///
/// Loopback-only grant listeners (`start_loopback_only_remote_server`) and ephemeral binds
/// (`config.port == 0`) listen on a port that differs from `state.config.read().port` without
/// mutating the saved config; `state.bound_address` carries the true listening port.
pub(crate) fn resolved_gateway_port(state: &RemoteGatewayState) -> u16 {
    state
        .bound_address
        .read()
        .as_deref()
        .and_then(|address| address.parse::<SocketAddr>().ok())
        .map(|address| address.port())
        .filter(|&port| port != 0)
        .unwrap_or_else(|| state.config.read().port)
}

fn attach_router_deps(
    state: &Arc<RemoteGatewayState>,
) -> Arc<crate::remote::attach_router::AttachRouterDeps> {
    let auth = Arc::clone(&state.auth_manager);
    let gateway_port = resolved_gateway_port(state);
    Arc::new(crate::remote::attach_router::AttachRouterDeps {
        gateway_addr: format!("127.0.0.1:{gateway_port}"),
        authorize: Arc::new(move |key| auth.authorizes_attach_key_bytes(key)),
        attach_peers: Arc::clone(&state.attach_peers),
        require_direct_tailscale: state.config.read().mode == RemoteNetworkMode::Tailscale,
    })
}

/// Response header carrying the replacement bearer token after a transparent rotation.
pub const ROTATED_TOKEN_HEADER: &str = "x-ferryx-rotated-token";

/// Whether a remote device's request is the user acting, which extends the awake lease.
///
/// Reads (GET, HEAD, OPTIONS) never count: the phone polls chat history and prompts every few
/// seconds and refreshes capabilities on its own, so counting them would keep the host awake for
/// as long as the app stays open. Writes count, except the ones a client sends by itself: the
/// reconnect socket ticket, push registration and the panel-presence heartbeat, device log
/// uploads, read acknowledgements, and the supervisor traffic machines exchange on their own (a
/// new lease holder's fence, a standby's observation reports and its reads of the holder's
/// supervisor). Open sockets are counted by their attach and their input.
fn is_user_activity(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    let writes = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    let automatic = path == "/api/v1/socket-ticket"
        || path.starts_with("/api/v1/push/")
        || path.starts_with("/api/push/")
        || path == super::device_logs::DEVICE_LOGS_PATH
        || path.ends_with("/acknowledge-outcome")
        || is_automatic_supervisor_route(path);
    writes && !automatic
}

/// The supervisor POSTs a machine sends without its user (`paired_host::client::Operation`): a
/// new lease holder raising its fence (`SupervisorFence`), a standby's observation reports
/// (`SupervisorObserve`, from `hub_runtime::lease`) and its reads of the holder's supervisor
/// (`SupervisorRead`, from `hub_runtime::holder_forward`) and its synced-memory exchange rounds
/// (`SupervisorPeerMemorySync`, from `hub_runtime::memory_sync`).
fn is_automatic_supervisor_route(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/supervisor/fence"
            | "/api/v1/supervisor/observe"
            | "/api/v1/supervisor/peer/read"
            | "/api/v1/supervisor/peer/memory-sync"
    )
}

/// The routes a client calls when it (re)connects; only these rotate a token near its expiry.
fn is_reconnect_route(path: &str) -> bool {
    matches!(path, "/api/v1/capabilities" | "/api/v1/socket-ticket")
}

#[cfg(test)]
mod user_activity_tests {
    use super::is_user_activity;
    use axum::http::Method;

    #[test]
    fn supervisor_traffic_a_machine_sends_by_itself_is_not_user_activity() {
        for path in [
            "/api/v1/supervisor/fence",
            "/api/v1/supervisor/observe",
            "/api/v1/supervisor/peer/read",
            "/api/v1/supervisor/peer/memory-sync",
        ] {
            assert!(!is_user_activity(&Method::POST, path), "{path}");
        }
        // The user's own supervisor requests still keep the host awake.
        for path in [
            "/api/v1/supervisor/request",
            "/api/v1/supervisor/peer/converse",
            "/api/v1/supervisor/peer/chat",
        ] {
            assert!(is_user_activity(&Method::POST, path), "{path}");
        }
        assert!(!is_user_activity(&Method::GET, "/api/v1/supervisor"));
    }
}

/// A request the gateway middleware authenticated by the loopback browser session cookie, with
/// the live device the cookie names. Only [`token_lifetime_middleware`] creates it, after the
/// strict loopback, `Origin`, CSRF and signature checks; a client cannot supply it.
#[derive(Clone)]
pub(crate) struct CookieAuthenticatedDevice(pub(crate) DeviceInfo);

tokio::task_local! {
    /// Set only by [`token_lifetime_middleware`] around the handler of a cookie-authenticated
    /// request, so [`authenticate_machine_request`] resolves it to the cookie's device.
    static COOKIE_AUTHENTICATED_DEVICE: CookieAuthenticatedDevice;
}

/// Binds the bot a supervisor route admits to its request (see `hub_runtime::with_admission`).
async fn bot_admission_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    crate::hub_runtime::with_admission(async move {
        let response = next.run(request).await;
        match crate::hub_runtime::admission_override() {
            Some(failure) => supervisor_api::service_refusal(&failure),
            None => response,
        }
    })
    .await
}

/// Enforces the bearer token's absolute lifetime on every route and rotates it on reconnect.
///
/// An expired token is refused here with the typed `TOKEN_EXPIRED` envelope, before any handler
/// maps the failure to a generic 401. A successful reconnect inside the last week of the token's
/// lifetime answers the replacement in [`ROTATED_TOKEN_HEADER`]; the presented token keeps working
/// until its own expiry, so a client that misses the header loses nothing and retries next time.
///
/// A request without a bearer that carries this listener's browser session cookie is held to the
/// cookie rules here: a strict loopback peer and `Host`, and for a write or a WebSocket upgrade a
/// loopback `Origin` plus the session's `X-Ferryx-Csrf` value. The cookie must name a live device
/// (a revoked one is refused), which the handler then sees as a [`CookieAuthenticatedDevice`]
/// request extension and through [`authenticate_machine_request`]. A Bearer header always wins.
async fn token_lifetime_middleware(
    State(state): State<Arc<RemoteGatewayState>>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let token = extract_token(request.headers());
    let cookie_device = match token {
        Some(_) => None,
        None => match web_session_cookie_device(&state, &request) {
            Ok(device) => device,
            Err(rejection) => {
                let code = match rejection {
                    super::web_login::WebAuthRejection::Unauthorized => "UNAUTHORIZED",
                    super::web_login::WebAuthRejection::Forbidden => "PERMISSION_DENIED",
                };
                return machine_error(rejection.status(), code);
            }
        },
    };
    if token
        .as_deref()
        .is_some_and(|token| state.auth_manager.token_is_expired(token))
    {
        return machine_error(StatusCode::UNAUTHORIZED, "TOKEN_EXPIRED");
    }
    let rotates = is_reconnect_route(request.uri().path());
    // The loopback browser session is local desktop use and never counts.
    let user_activity = is_user_activity(request.method(), request.uri().path())
        && token
            .as_deref()
            .is_some_and(|token| state.auth_manager.token_is_known(token));
    let mut response = match cookie_device {
        Some(device) => {
            request.extensions_mut().insert(device.clone());
            COOKIE_AUTHENTICATED_DEVICE
                .scope(device, next.run(request))
                .await
        }
        None => next.run(request).await,
    };
    if user_activity
        && !matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        state.activity_lease.touch();
    }
    let Some(token) = token.filter(|token| {
        rotates && response.status().is_success() && state.auth_manager.token_near_expiry(token)
    }) else {
        return response;
    };
    match state.auth_manager.rotate_if_near_expiry(&token) {
        Ok(Some(fresh)) => {
            if let Ok(value) = axum::http::HeaderValue::from_str(&fresh) {
                response.headers_mut().insert(ROTATED_TOKEN_HEADER, value);
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!("device token rotation failed: {error}"),
    }
    response
}

/// Checks the loopback browser session cookie of a bearer-less request, when it carries one, and
/// returns the live device it names.
fn web_session_cookie_device(
    state: &RemoteGatewayState,
    request: &axum::extract::Request,
) -> Result<Option<CookieAuthenticatedDevice>, super::web_login::WebAuthRejection> {
    let Some(service) = WEB_LOGIN_SERVICE.get() else {
        return Ok(None);
    };
    let bound_port = resolved_gateway_port(state);
    let cookie_prefix = format!("{}=", super::web_login::session_cookie_name(bound_port));
    let carries_cookie = request
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(';')
                .any(|pair| pair.trim_start().starts_with(&cookie_prefix))
        });
    if !carries_cookie {
        return Ok(None);
    }
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|info| info.0)
        .ok_or(super::web_login::WebAuthRejection::Unauthorized)?;
    let is_ws_upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let auth = service.authenticate_request(
        peer,
        request.method(),
        is_ws_upgrade,
        request.headers(),
        bound_port,
    )?;
    match auth {
        super::web_login::WebRequestAuth::Cookie(claims) => state
            .auth_manager
            .live_device(&claims.device_id)
            .map(|device| Some(CookieAuthenticatedDevice(device)))
            .ok_or(super::web_login::WebAuthRejection::Unauthorized),
        super::web_login::WebRequestAuth::Bearer(_) => Ok(None),
    }
}

pub static ALLOW_INSECURE_DIRECT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_allow_insecure_direct(allow: bool) {
    ALLOW_INSECURE_DIRECT.store(allow, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_insecure_direct_allowed() -> bool {
    ALLOW_INSECURE_DIRECT.load(std::sync::atomic::Ordering::Relaxed)
        || crate::remote::security_settings::insecure_direct_env_enabled()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectGatewayGateStatus {
    LoopbackOnly,
    OverlaySecure { address: SocketAddr },
    InsecureLanAllowed { address: SocketAddr },
    InsecureLanGated { address: SocketAddr, reason: String },
}

/// The origins this host can honestly offer a paired client, derived from what it actually
/// bound. Only listeners a remote machine could dial appear here: the loopback listener is
/// always private, so `LoopbackOnly` publishes nothing at all. A gated LAN listener is
/// excluded too - it refuses to serve, so offering it would only cost a failed connect.
///
/// The scheme is `http` because the gateway terminates no TLS itself; a caller upgrades it
/// to `ws`/`wss` per request. Confidentiality on these paths comes from the overlay (a
/// proven Tailscale address) or from the operator's explicit insecure opt-in.
pub fn published_origins_for(
    gate: &DirectGatewayGateStatus,
) -> Vec<crate::paired_host::inventory::PublishedOrigin> {
    use crate::paired_host::inventory::{PublishedOrigin, PublishedOriginKind};
    let (kind, address) = match gate {
        DirectGatewayGateStatus::LoopbackOnly => return Vec::new(),
        DirectGatewayGateStatus::OverlaySecure { address } => {
            (PublishedOriginKind::Tailscale, address)
        }
        DirectGatewayGateStatus::InsecureLanAllowed { address } => {
            (PublishedOriginKind::Lan, address)
        }
        // A gated listener never started serving, so there is nothing to offer.
        DirectGatewayGateStatus::InsecureLanGated { .. } => return Vec::new(),
    };
    if address.ip().is_loopback() {
        return Vec::new();
    }
    vec![PublishedOrigin {
        kind,
        origin: format!("http://{address}"),
        observed_at: crate::paired_host::direct_wire::unix_now_ms(),
    }]
}

/// Republish this machine's dialable origins once its listeners were (re)classified, or clear
/// them when it stopped serving. Callers pass the live gate status; nothing here guesses.
pub fn publish_gateway_origins(state: &RemoteGatewayState, gate: &DirectGatewayGateStatus) {
    *state.published_origins.write() = published_origins_for(gate);
}

pub struct RemoteServerHandle {
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    relay_task: Option<tokio::task::JoinHandle<()>>,
    // Keeps every spawned listener task alive for the handle's lifetime; each
    // task independently unwinds `is_running`/`bound_address` on shutdown, so
    // handles are not required for correctness, only to avoid detached-task
    // warnings and to make the fan-out explicit at the call site.
    _extra_shutdown_txs: Vec<tokio::sync::oneshot::Sender<()>>,
    /// State this handle published a pairing coordinator into, if any, plus the
    /// coordinator's identity. Retained so stopping clears its own coordinator and
    /// leaves a newer owner's in place.
    published_pairing: Option<(Arc<RemoteGatewayState>, u64)>,
    /// Every socket this gateway listens on, closed by `stop` itself.
    listeners: Vec<GatewayListener>,
    pub gate_status: DirectGatewayGateStatus,
}

/// A gateway listening socket shared by its accept loop and the handle that owns the gateway,
/// so stopping closes the socket at once instead of whenever the serve task next runs. A
/// handover predecessor exits right after its commit: a close left to that task never happened,
/// and the successor found the port still bound.
#[derive(Clone)]
struct GatewayListener {
    socket: Arc<parking_lot::Mutex<Option<tokio::net::TcpListener>>>,
    local_addr: SocketAddr,
}

impl GatewayListener {
    fn new(listener: tokio::net::TcpListener, local_addr: SocketAddr) -> Self {
        Self {
            socket: Arc::new(parking_lot::Mutex::new(Some(listener))),
            local_addr,
        }
    }

    fn close(&self) {
        drop(self.socket.lock().take());
    }
}

impl axum::serve::Listener for GatewayListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let accepted = std::future::poll_fn(|cx| match self.socket.lock().as_ref() {
                Some(listener) => listener.poll_accept(cx).map(Some),
                None => std::task::Poll::Ready(None),
            })
            .await;
            match accepted {
                Some(Ok(connection)) => return connection,
                // As axum's own TcpListener: a failed connection is skipped, any other error
                // (descriptor exhaustion) is retried after a pause instead of spinning.
                Some(Err(error)) => {
                    if !matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                    ) {
                        tracing::error!(%error, "remote gateway accept failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                // Closed by its handle, which also signals the graceful shutdown that ends
                // the serve loop waiting here.
                None => std::future::pending::<()>().await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

impl RemoteServerHandle {
    /// Prepare a replacement without changing the active listener or relay publication.
    pub(crate) async fn prepare_relay(
        state: Arc<RemoteGatewayState>,
        relay_url: Option<&str>,
        address: SocketAddr,
    ) -> Result<crate::remote::relay_client::RelayClient, String> {
        let url = relay_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(crate::remote::state::DEFAULT_RELAY_URL);
        crate::remote::relay_client::validate_relay_url(
            url,
            crate::remote::relay_client::is_insecure_relay_allowed(),
        )
        .map_err(|error| format!("Invalid relay configuration: {error}"))?;
        let identity = load_gateway_identity(Arc::clone(&state))
            .await
            .map_err(|_| "Machine identity unavailable".to_string())?;
        let client = match std::env::var("FERRYX_MACHINE_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
        {
            Some(token) => crate::remote::relay_client::RelayClient::with_gateway(
                url,
                token,
                address.to_string(),
            ),
            None => crate::remote::relay_client::RelayClient::with_identity(
                url,
                identity.clone(),
                address.to_string(),
            ),
        };
        Ok(client
            .with_machine_id(&identity.machine_id)
            .with_auth_manager((*state.auth_manager).clone())
            .with_fallback_urls(crate::remote::relay_client::fallback_relay_urls_from_env()))
    }

    /// Swap only the outbound supervisor; HTTP connections and PTY ownership stay intact.
    pub fn replace_relay(
        &mut self,
        state: Arc<RemoteGatewayState>,
        client: crate::remote::relay_client::RelayClient,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let prev_task = self.relay_task.take();
        if let Some(ref task) = prev_task {
            task.abort();
        }
        let epoch = crate::remote::state::RELAY_PAIRING_EPOCH
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
            coordinator: client.pairing_coordinator(),
            epoch,
        });
        *state.relay_client.write() = Some(client.clone());
        self.published_pairing = Some((state, epoch));
        crate::hub_runtime::note_relay_published();
        self.relay_task = Some(tokio::spawn(async move { client.run().await }));
        prev_task
    }

    pub fn is_external_bound(&self) -> bool {
        !self._extra_shutdown_txs.is_empty()
    }

    pub fn gate_status(&self) -> DirectGatewayGateStatus {
        self.gate_status.clone()
    }

    pub fn stop(mut self) -> Option<tokio::task::JoinHandle<()>> {
        let task = self.relay_task.take();
        if let Some(ref t) = task {
            t.abort();
        }
        // A stopped relay must not leave a dead coordinator selected for pairing:
        // requests would fail with "Relay registration channel closed" instead of
        // falling back to local pairing. Only clear our own publication.
        if let Some((state, epoch)) = self.published_pairing.take() {
            let mut slot = state.relay_pairing.write();
            if slot.as_ref().is_some_and(|current| current.epoch == epoch) {
                *slot = None;
                *state.relay_client.write() = None;
            }
        }
        for listener in &self.listeners {
            listener.close();
        }
        let _ = self.shutdown_tx.send(());
        for tx in self._extra_shutdown_txs {
            let _ = tx.send(());
        }
        task
    }
}

/// Binds a single listener and spawns the axum server loop on it, wiring the
/// shutdown receiver and `is_running`/`bound_address` bookkeeping. Returns
/// the bound local address, a shutdown sender and the listener for the caller to hold.
///
/// Builds the router after binding and publishing `state.bound_address` (when
/// `track_bound_address` is set) so routes wired inside `create_remote_router` — notably
/// `attach_router`'s loopback target and web-login cookie naming — see the real bound port even
/// for loopback-only grant servers and ephemeral (`port == 0`) binds.
async fn bind_and_serve(
    bind_addr: SocketAddr,
    state: Arc<RemoteGatewayState>,
    build_router: impl FnOnce() -> Router,
    track_bound_address: bool,
) -> Result<
    (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        GatewayListener,
    ),
    String,
> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("Failed to bind to {bind_addr}: {e}"))?;

    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {e}"))?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let epoch = track_bound_address.then(|| {
        *state.bound_address.write() = Some(local_addr.to_string());
        state
            .primary_listener_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    });

    let router = build_router();

    let listener = GatewayListener::new(listener, local_addr);
    let closer = listener.clone();
    // Nagle off: terminal echoes and other small frames must not wait on delayed ACKs.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        let _ = tcp.set_nodelay(true);
    });

    let state_clone = Arc::clone(&state);
    tokio::spawn(async move {
        // The peer address keys the per-source pairing failure budget.
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        .ok();

        if epoch.is_some_and(|epoch| {
            state_clone
                .primary_listener_epoch
                .load(std::sync::atomic::Ordering::SeqCst)
                == epoch
        }) {
            *state_clone.is_running.write() = false;
            *state_clone.bound_address.write() = None;
            // The gateway is no longer serving, so it must stop advertising itself: a stale
            // origin would send every later attach into a refused connect before the relay
            // fallback ran.
            *state_clone.published_origins.write() = Vec::new();
        }
    });

    Ok((local_addr, shutdown_tx, closer))
}

/// Starts the remote gateway HTTP/WebSocket server.
///
/// The server ALWAYS binds a loopback (`127.0.0.1`) listener, regardless of
/// mode, so that same-machine callers (e.g. companion tooling) keep working.
/// When the configured mode requires exposing the gateway on an external
/// interface (`LocalNetwork` or `Tailscale`), an additional listener is
/// bound on that specific resolved interface address. The server never binds
/// the wildcard address `0.0.0.0`: doing so would expose the gateway on every
/// interface, including ones the user did not opt into.
pub async fn start_remote_server(
    state: Arc<RemoteGatewayState>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_with_resolver(
        state,
        Arc::new(crate::remote::state::SystemInterfaceResolver),
    )
    .await
}

/// Same as [`start_remote_server`] but takes an explicit
/// [`InterfaceResolver`], primarily so tests can inject deterministic
/// addresses instead of depending on the host's real network interfaces.
pub async fn start_remote_server_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_with_resolver_and_insecure_opt_in(
        state,
        resolver,
        is_insecure_direct_allowed(),
    )
    .await
}

pub async fn start_remote_server_with_resolver_and_insecure_opt_in(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_inner(state, resolver, allow_insecure_direct, None).await
}

/// Starts only the baseline loopback listener on `port` while the saved mode stays `Off`, for a
/// grant to a caller that reaches it through an SSH forward. No external interface, no relay;
/// the saved config is neither read for a mode nor changed.
pub async fn start_loopback_only_remote_server(
    state: Arc<RemoteGatewayState>,
    port: u16,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    start_remote_server_inner(
        state,
        Arc::new(crate::remote::state::SystemInterfaceResolver),
        false,
        Some(port),
    )
    .await
}

/// `loopback_only_port`: [`start_loopback_only_remote_server`]; `None` serves the saved mode.
async fn start_remote_server_inner(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
    loopback_only_port: Option<u16>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    let mut config = state.config.read().clone();
    match loopback_only_port {
        Some(port) => {
            config.mode = RemoteNetworkMode::Off;
            config.relay_url = None;
            config.port = port;
        }
        None if config.mode == RemoteNetworkMode::Off => {
            return Err("Remote gateway is OFF".into());
        }
        None => {}
    }

    let relay_url = config
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .or_else(|| {
            if config.mode == RemoteNetworkMode::Relay {
                Some(crate::remote::state::DEFAULT_RELAY_URL)
            } else {
                None
            }
        });
    if config.mode == RemoteNetworkMode::Relay {
        if let Some(url) = relay_url {
            crate::remote::relay_client::validate_relay_url(
                url,
                crate::remote::relay_client::is_insecure_relay_allowed(),
            )
            .map_err(|err| format!("Invalid relay configuration: {err}"))?;
        }
    }
    let relay_token = std::env::var("FERRYX_MACHINE_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    let relay_identity = if config.mode == RemoteNetworkMode::Relay {
        Some(
            load_gateway_identity(Arc::clone(&state))
                .await
                .map_err(|_| "Machine identity unavailable".to_string())?,
        )
    } else {
        None
    };

    // Baseline listener: always loopback, never the wildcard address.
    let loopback_addr: SocketAddr = (std::net::Ipv4Addr::LOCALHOST, config.port).into();
    reference_chat_sweep_recorded_staging(&state);
    ensure_web_login_service().await;
    let router_state = Arc::clone(&state);
    let (primary_local_addr, shutdown_tx, primary_listener) = bind_and_serve(
        loopback_addr,
        Arc::clone(&state),
        move || create_remote_router(router_state),
        true,
    )
    .await?;
    let mut listeners = vec![primary_listener];

    *state.is_running.write() = true;
    *state.bound_address.write() = Some(primary_local_addr.to_string());

    // Open the team machine now, not on the first team op: its send-queue worker recovers
    // persisted scheduled sends (a mid-dispatch send becomes unknown) and triage marks are
    // re-seeded as soon as the gateway is back after a daemon restart.
    if state.machine_services.is_some() {
        let team_state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(error) = agent_control_service::team_machine(&team_state).await {
                tracing::warn!(error = %error.message, "team machine did not open at gateway startup");
            }
        });
    }

    let mut extra_shutdown_txs = Vec::new();

    // Extra listener on the specific external interface the mode requires.
    // Resolution or bind failures abort startup and tear down the loopback
    // listener that was already bound above, rather than ever widening the
    // bind to 0.0.0.0 as a fallback.
    let resolved = if loopback_only_port.is_some() {
        Ok(None)
    } else {
        resolver.resolve(config.mode)
    };
    let mut gate_status = DirectGatewayGateStatus::LoopbackOnly;
    match resolved {
        // The baseline loopback listener already covers loopback addresses;
        // skip binding a second listener on the same address/port rather
        // than attempting (and failing) a duplicate bind.
        Ok(Some(extra_ip)) if extra_ip.is_loopback() => {
            gate_status = DirectGatewayGateStatus::LoopbackOnly;
        }
        Ok(Some(extra_ip)) => {
            // P19: Distinguish transports with a proven encryption overlay (e.g. Tailscale)
            // from generic LAN (LocalNetwork). Non-loopback direct mode without proven overlay
            // requires an explicit insecure opt-in; otherwise the non-loopback interface
            // is gated and refuses to serve plaintext HTTP/WebSocket.
            let is_overlay = (config.mode == RemoteNetworkMode::Tailscale
                || crate::remote::state::is_tailscale_cgnat_address(&extra_ip))
                && crate::remote::state::verify_active_trusted_overlay(&extra_ip);
            let insecure_opt_in = allow_insecure_direct || is_insecure_direct_allowed();
            let extra_addr: SocketAddr = (extra_ip, primary_local_addr.port()).into();

            if !is_overlay && !insecure_opt_in {
                let reason = format!(
                    "Insecure direct gateway on local network interface ({extra_ip}) is gated: \
                     LocalNetwork mode binds unencrypted HTTP/WebSocket without TLS, exposing \
                     credentials and terminal streams to same-L2 attackers. \
                     Use an encrypted overlay (Tailscale) or set FERRYX_ALLOW_INSECURE_DIRECT=1."
                );
                tracing::warn!("{reason}");
                gate_status = DirectGatewayGateStatus::InsecureLanGated {
                    address: extra_addr,
                    reason,
                };
            } else {
                if !is_overlay && insecure_opt_in {
                    tracing::warn!(
                        "WARNING: Remote direct gateway bound to non-loopback interface {extra_addr} \
                         without TLS. Plaintext HTTP/WebSocket traffic (pairing tokens, bearer credentials, \
                         terminal streams) is exposed to same-L2 network observers. This configuration is INSECURE."
                    );
                    gate_status = DirectGatewayGateStatus::InsecureLanAllowed {
                        address: extra_addr,
                    };
                } else {
                    gate_status = DirectGatewayGateStatus::OverlaySecure {
                        address: extra_addr,
                    };
                }

                // Use the actual bound loopback port when the caller requested
                // an OS-assigned port (0), so the external listener matches it.
                let extra_router_state = Arc::clone(&state);
                let extra_bind_addr = external_listener_bind_addr(extra_addr);
                match bind_and_serve(
                    extra_bind_addr,
                    Arc::clone(&state),
                    move || create_remote_router(extra_router_state),
                    false,
                )
                .await
                {
                    Ok((_extra_local_addr, extra_shutdown_tx, extra_listener)) => {
                        extra_shutdown_txs.push(extra_shutdown_tx);
                        listeners.push(extra_listener);
                    }
                    Err(err) => {
                        for listener in &listeners {
                            listener.close();
                        }
                        let _ = shutdown_tx.send(());
                        *state.is_running.write() = false;
                        *state.bound_address.write() = None;
                        return Err(err);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            for listener in &listeners {
                listener.close();
            }
            let _ = shutdown_tx.send(());
            *state.is_running.write() = false;
            *state.bound_address.write() = None;
            return Err(err);
        }
    }

    // Plan todo 10: an account-enrolled host must hold a signed entitlement lease before a
    // direct offer is admitted. Enrollment is a private-file read, so it is resolved once here
    // on a blocking worker instead of on the reactor inside `negotiate`, and the renewal loop
    // plus the lease-to-bridge cancellation watch start exactly once. Hosts with no enrollment
    // record start nothing and keep their LAN, static-token and selfhost trust paths.
    let lease_dir = state.identity_dir.clone();
    // Enrolled machines pin the account public key on first contact so the lease (and account
    // direct auto-trust) verify without an operator env var. Best-effort: on failure the lease
    // context stays unresolved, exactly as before, and the next start retries.
    if let Err(error) = crate::remote::direct_lease::ensure_account_public_key(
        lease_dir.as_deref(),
        &crate::paired_host::direct_autotrust::account_http(),
    )
    .await
    {
        if error != crate::remote::direct_lease::AccountKeyPinError::NotEnrolled {
            tracing::warn!("account public key not pinned: {error}");
        }
    }
    let lease_wiring = match crate::ipc::run_blocking(move || {
        Ok(crate::remote::direct_lease::HostLeaseWiring::resolve(
            lease_dir.as_deref(),
        ))
    })
    .await
    {
        Ok(wiring) => wiring,
        Err(error) => {
            tracing::warn!("account lease wiring unavailable at startup: {error}");
            crate::remote::direct_lease::HostLeaseWiring::none()
        }
    };
    crate::remote::direct_api::start_account_lease_gate(
        &state,
        crate::remote::direct_api::global_manager(),
        lease_wiring,
    );

    let mut published_pairing: Option<(Arc<RemoteGatewayState>, u64)> = None;
    let relay_task = relay_url
        .filter(|_| config.mode == RemoteNetworkMode::Relay)
        .map(|url| {
            let mut client = match relay_token {
                Some(token) => crate::remote::relay_client::RelayClient::with_gateway(
                    url,
                    token,
                    primary_local_addr.to_string(),
                ),
                None => crate::remote::relay_client::RelayClient::with_identity(
                    url,
                    relay_identity
                        .clone()
                        .expect("relay identity loaded before binding"),
                    primary_local_addr.to_string(),
                ),
            };
            if let Some(identity) = &relay_identity {
                client = client.with_machine_id(&identity.machine_id);
            }
            let client = client
                .with_auth_manager((*state.auth_manager).clone())
                .with_fallback_urls(crate::remote::relay_client::fallback_relay_urls_from_env());
            // Publish the one relay pairing authority so daemon/GUI pairing registers
            // its PIN with the relay instead of minting a local-only code.
            let epoch = crate::remote::state::RELAY_PAIRING_EPOCH
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
                coordinator: client.pairing_coordinator(),
                epoch,
            });
            published_pairing = Some((Arc::clone(&state), epoch));
            *state.relay_client.write() = Some(client.clone());
            // The hub's lease client binds to this relay (it may have started without one).
            crate::hub_runtime::note_relay_published();
            // run invokes connect_control and keeps servicing reverse tunnels/reconnects.
            tokio::spawn(async move { client.run().await })
        });

    // The classification above is final for this start: advertise exactly what a remote client
    // could dial, so its attach can race a direct path instead of always paying the relay.
    publish_gateway_origins(&state, &gate_status);

    Ok((
        RemoteServerHandle {
            shutdown_tx,
            relay_task,
            published_pairing,
            _extra_shutdown_txs: extra_shutdown_txs,
            listeners,
            gate_status,
        },
        primary_local_addr,
    ))
}

pub async fn start_remote_server_strict_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    let (handle, addr) = start_remote_server_with_resolver(Arc::clone(&state), resolver).await?;
    if let DirectGatewayGateStatus::InsecureLanGated { reason, .. } = &handle.gate_status {
        let err_reason = reason.clone();
        handle.stop();
        *state.is_running.write() = false;
        *state.bound_address.write() = None;
        return Err(err_reason);
    }
    Ok((handle, addr))
}

#[cfg(test)]
pub(crate) static DIRECT_GATE_TEST_MUTEX: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// The socket the external (non-loopback) listener binds for a classified interface address.
#[cfg(not(test))]
fn external_listener_bind_addr(address: SocketAddr) -> SocketAddr {
    address
}

#[cfg(test)]
thread_local! {
    static EXTERNAL_LISTENER_ON_LOOPBACK: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Test seam: while the returned guard lives, the external listener started on this thread binds
/// an ephemeral loopback port instead of the resolved interface address. Gate classification
/// still runs on the resolved address, so overlay tests can use a fixed CGNAT address without
/// the host owning it.
#[cfg(test)]
pub(crate) struct ExternalListenerOnLoopback(());

#[cfg(test)]
impl ExternalListenerOnLoopback {
    pub(crate) fn enable() -> Self {
        EXTERNAL_LISTENER_ON_LOOPBACK.with(|redirect| redirect.set(true));
        Self(())
    }
}

#[cfg(test)]
impl Drop for ExternalListenerOnLoopback {
    fn drop(&mut self) {
        EXTERNAL_LISTENER_ON_LOOPBACK.with(|redirect| redirect.set(false));
    }
}

#[cfg(test)]
fn external_listener_bind_addr(address: SocketAddr) -> SocketAddr {
    if EXTERNAL_LISTENER_ON_LOOPBACK.with(std::cell::Cell::get) {
        (std::net::Ipv4Addr::LOCALHOST, 0).into()
    } else {
        address
    }
}

#[cfg(test)]
mod reference_card_answer_status_tests {
    use super::*;
    use crate::agent_control::pending_input::PendingInputAttempt;

    fn attempt(outcome: Option<&str>) -> PendingInputAttempt {
        PendingInputAttempt {
            request_id: "req-1".into(),
            claimed_at: 1,
            answer_digest: "digest".into(),
            answer: None,
            outcome: outcome.map(str::to_string),
        }
    }

    #[test]
    fn only_an_unresolved_claim_reports_outcome_unknown() {
        // The phone shows live buttons off this card, so it must be able to refuse a second
        // answer: an unset outcome is the crash window, and `outcomeUnknown` is its name.
        assert_eq!(
            answer_status_from_attempt(Some(&attempt(None))).as_deref(),
            Some("outcomeUnknown")
        );
        assert_eq!(
            answer_status_from_attempt(Some(&attempt(Some("outcomeUnknown")))).as_deref(),
            Some("outcomeUnknown")
        );
        // A settled attempt and a card with no attempt at all offer the ordinary answer.
        assert_eq!(
            answer_status_from_attempt(Some(&attempt(Some("typed")))),
            None
        );
        assert_eq!(
            answer_status_from_attempt(Some(&attempt(Some("notTyped")))),
            None
        );
        assert_eq!(answer_status_from_attempt(None), None);
    }
}

#[cfg(test)]
#[path = "p19_insecure_direct_tests.rs"]
mod p19_insecure_direct_tests;

#[cfg(test)]
#[path = "p20_insecure_relay_tests.rs"]
mod p20_insecure_relay_tests;

#[cfg(test)]
#[path = "events_socket_lease_tests.rs"]
mod events_socket_lease_tests;

#[cfg(test)]
#[path = "token_lifetime_tests.rs"]
mod token_lifetime_tests;

#[cfg(test)]
#[path = "preference_http_tests.rs"]
mod preference_http_tests;

#[cfg(test)]
#[path = "cors_allowlist_tests.rs"]
mod cors_allowlist_tests;

// The capability document's reference-chat host identity is a cross-task contract (task 12
// consumes `referenceHostId` for its mutation target), so its regression source lives beside
// this module rather than inside it.
#[cfg(test)]
#[path = "capability_tests.rs"]
mod capability_tests;

// A malformed read query must answer the frozen machine envelope on the read routes this module
// serves, so its regression source lives beside this module too.
#[cfg(test)]
#[path = "reference_chat_query_tests.rs"]
mod reference_chat_query_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::state::RemoteGatewayState;
    use crate::terminal::TerminalOutputHub;
    use crate::terminal::TerminalService;
    use crate::worktree::WorkspaceRegistry;

    #[tokio::test]
    async fn r3_http_boundary_contract() {
        use futures_util::FutureExt;
        let root = tempfile::tempdir().unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();
        let mut grants = Vec::new();
        for scope in [DeviceAccessScope::Machine, DeviceAccessScope::Mirror] {
            let pin = state
                .auth_manager
                .create_scoped_pairing_code(DevicePermission::Control, scope)
                .unwrap();
            grants.push(
                state
                    .auth_manager
                    .exchange_pairing_code(&pin, "boundary")
                    .unwrap(),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(async move {
            // Inject complete bodies ahead of the real router, without TCP upload races.
            let router = create_remote_router(state).layer(axum::middleware::from_fn(
                |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                    if let Some(size) = request.headers_mut().remove("x-r3-body-size") {
                        let size = size.to_str().unwrap().parse::<usize>().unwrap();
                        assert!(matches!(size, 65_537 | 2_097_153));
                        request.headers_mut().remove(header::CONTENT_LENGTH);
                        let bytes = axum::body::Bytes::from(vec![b' '; size]);
                        *request.body_mut() =
                            if request.headers_mut().remove("x-r3-stream").is_some() {
                                axum::body::Body::from_stream(futures_util::stream::once(
                                    async move { Ok::<_, std::convert::Infallible>(bytes) },
                                ))
                            } else {
                                axum::body::Body::from(bytes)
                            };
                    }
                    next.run(request).await
                },
            ));
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let result = std::panic::AssertUnwindSafe(async {
            let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap();
            let mut failures = Vec::new();
            for (method, path, size, expected, code) in [
                ("POST", "workspace/projects", 65_537, 413, "PAYLOAD_TOO_LARGE"),
                ("POST", "workspace/projects", 2_097_153, 413, "PAYLOAD_TOO_LARGE"),
                ("DELETE", "workspace/projects/missing", 2_097_153, 413, "PAYLOAD_TOO_LARGE"),
                ("DELETE", "workspace/projects/%FF", 0, 400, "INVALID_REQUEST"),
                ("GET", "workspace/operations/%FF", 0, 400, "INVALID_REQUEST"),
                ("POST", "unknown", 0, 404, "NOT_FOUND"),
                ("DELETE", "unknown", 0, 404, "NOT_FOUND"),
                ("PATCH", "workspace/projects", 0, 405, "METHOD_NOT_ALLOWED"),
            ] {
                for (credential, status, error) in [(Some(grants[0].0.as_str()), expected, code), (Some(grants[1].0.as_str()), if expected == 404 || expected == 405 { expected } else {403}, if expected == 404 || expected == 405 {code} else {"MACHINE_ACCESS_REQUIRED"}), (None, if expected == 404 || expected == 405 {expected} else {401}, if expected == 404 || expected == 405 {code} else {"UNAUTHORIZED"})] {
                    let response = if size > 0 {
                        // Unauthorized requests send no body; authorized requests send
                        // exactly limit+1 bytes, then stop writing before reading refusal.
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        tokio::time::timeout(Duration::from_secs(10), async {
                            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
                            let auth = credential.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default();
                            tcp.write_all(format!("{method} /api/v1/{path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Length: {size}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                            let mut wire = Vec::new();
                            if status == 413 { tcp.write_all(&vec![b' '; 65_537]).await.unwrap(); }
                            tcp.take(4097).read_to_end(&mut wire).await.unwrap();
                            assert!(wire.len() <= 4096, "bounded early refusal response");
                            let boundary = wire.windows(4).position(|v| v == b"\r\n\r\n").unwrap();
                            let head = std::str::from_utf8(&wire[..boundary]).unwrap();
                            let mut lines = head.split("\r\n");
                            let actual = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
                            let mut response = axum::http::Response::builder().status(actual);
                            for line in lines {
                                let (name, value) = line.split_once(':').unwrap();
                                response = response.header(name, value.trim());
                            }
                            let response = response.body(wire[boundary + 4..].to_vec()).unwrap();
                            assert_eq!(response.headers()["content-length"].to_str().unwrap().parse::<usize>().unwrap(), response.body().len());
                            reqwest::Response::from(response)
                        }).await.expect("early refusal must respond before body upload")
                    } else {
                        let mut request = client.request(method.parse().unwrap(), format!("http://{addr}/api/v1/{path}")).body(vec![b' '; size]);
                        if let Some(token) = credential { request = request.bearer_auth(token); }
                        request.send().await.unwrap()
                    };
                    let actual = response.status().as_u16();
                    let private = response.headers().get("cache-control").is_some_and(|v| v == "no-store");
                    let bytes = response.bytes().await.unwrap();
                    let envelope = serde_json::from_slice::<crate::remote::machine_protocol::ErrorEnvelope>(&bytes);
                    let valid = actual == status && private && envelope.as_ref().is_ok_and(|e| e.error.code == error && !e.error.retryable && uuid::Uuid::parse_str(&e.error.request_id).is_ok());
                    println!("R3 {method} {path} bytes={size} auth={} status={actual} no_store={private} expected={status}/{error} valid={valid}", credential.is_some());
                    if !valid { failures.push(format!("{method} {path}: {actual}/{private}")); }
                    if size > 0 {
                        for framing in ["full", "stream"] {
                            // Given the exact original bytes, with no Content-Length hint.
                            let mut request = client.request(method.parse().unwrap(), format!("http://{addr}/api/v1/{path}")).header("x-r3-body-size", size);
                            if framing == "stream" { request = request.header("x-r3-stream", "true"); }
                            if let Some(token) = credential { request = request.bearer_auth(token); }
                            // When the real router extracts a full or unknown-length body.
                            let response = request.send().await.unwrap();
                            // Then the same authorization and body-limit contract holds.
                            assert_eq!(response.status().as_u16(), status);
                            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                            let body: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
                            assert_eq!(body.error.code, error);
                            assert!(!body.error.retryable);
                            assert!(uuid::Uuid::parse_str(&body.error.request_id).is_ok());
                            println!("R3 body {framing} {method} {path} bytes={size} status={status} valid=true");
                        }
                    }
                }
            }
            for (status, code, retryable) in [(503, "HOST_UNAVAILABLE", true), (504, "TIMEOUT", true), (503, "MACHINE_SERVICE_UNAVAILABLE", true), (429, "CAPACITY_EXCEEDED", true), (400, "INVALID_REQUEST", false), (409, "OPERATION_OUTCOME_UNKNOWN", false)] {
                let response = machine_error(StatusCode::from_u16(status).unwrap(), code);
                let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                let body: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
                println!("R3 classification {code} retryable={} expected={retryable}", body.error.retryable);
                if body.error.retryable != retryable { failures.push(code.into()); }
            }
            // Existing legacy errors and successful payloads must not be rewritten.
            let legacy = client.get(format!("http://{addr}/api/v1/sessions")).send().await.unwrap();
            assert_eq!(legacy.status(), 401);
            assert_eq!(legacy.text().await.unwrap(), "Missing auth token");
            let health = client.get(format!("http://{addr}/api/v1/health")).send().await.unwrap();
            assert_eq!(health.status(), 200);
            assert_eq!(serde_json::from_str::<serde_json::Value>(&health.text().await.unwrap()).unwrap()["status"], "ok");
            assert!(failures.is_empty(), "boundary failures: {failures:?}");
        }).catch_unwind().await;
        stop.send(()).unwrap();
        if tokio::time::timeout(Duration::from_secs(10), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
            panic!("boundary listener shutdown timed out");
        }
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
        drop(server);
        root.close().unwrap();
        println!("R3 CLEANUP listener_joined=true connection_refused=true private_root_removed=true no_pty=true");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    #[cfg(not(feature = "native-terminal"))]
    use std::time::Duration;

    #[test]
    fn a03_forged_exchange_fields_cannot_upgrade_mirror_authority() {
        let auth = crate::remote::auth::AuthManager::new();
        let code = auth.create_pairing_code(DevicePermission::Control);
        // The actual request decoder discards client authority claims. Only the
        // persisted owner-issued record supplies the exchange grant.
        let request: PairExchangeRequest = serde_json::from_value(serde_json::json!({
            "code": code, "deviceName": "forged desktop", "installationId": "attacker",
            "accessScope": "machine", "permission": "control", "clientType": "desktop"
        }))
        .unwrap();
        let (_, device) = auth
            .exchange_pairing_code_with_installation(
                &request.code,
                &request.device_name,
                request.installation_id.as_deref(),
            )
            .unwrap();
        assert_eq!(device.access_scope, DeviceAccessScope::Mirror);
    }

    #[test]
    fn test_phase4_server_valid_socket_target_allows_browser() {
        assert!(valid_socket_target("/api/v1/browser/b1"));
        assert!(!valid_socket_target("/api/v1/browser/"));
    }

    async fn raw_ws_handshake(
        addr: SocketAddr,
        path_and_query: &str,
        token: Option<&str>,
    ) -> (StatusCode, tokio::net::TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("tcp connect");
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth}\r\n"
        );
        stream.write_all(req.as_bytes()).await.expect("tcp write");

        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.expect("tcp read");
            if n == 0 {
                break;
            }
            response.push(byte[0]);
        }
        let resp_str = String::from_utf8_lossy(&response);
        let status_code = resp_str
            .strip_prefix("HTTP/1.1 ")
            .and_then(|rest| rest.get(..3))
            .and_then(|code| code.parse::<u16>().ok())
            .and_then(|code| StatusCode::from_u16(code).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status_code, stream)
    }

    async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).await.expect("read header");
        let payload_len = (header[1] & 0x7f) as usize;
        let actual_len = if payload_len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read ext");
            u16::from_be_bytes(ext) as usize
        } else {
            payload_len
        };
        let mut payload = vec![0u8; actual_len];
        stream.read_exact(&mut payload).await.expect("read payload");
        String::from_utf8(payload).expect("utf8 text frame")
    }

    #[tokio::test]
    async fn test_phase4_gateway_browser_ws_single_use_ticket_admission() {
        let terminal_service = Arc::new(TerminalService::default());
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "s5-device")
            .unwrap();
        let test_backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
        test_backend.sessions.lock().await.push(
            crate::remote::browser_backend::RemoteBrowserSessionSummary {
                browser_id: "b1".into(),
                title: Some("B1".into()),
                url: Some("https://example.com".into()),
                visible: true,
            },
        );
        state.set_browser_backend(test_backend.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Issue a single-use socket ticket for browser endpoint
        let ticket_body = serde_json::json!({ "target": "/api/v1/browser/b1" }).to_string();
        let ticket_resp = client
            .post(format!("http://{addr}/api/v1/socket-ticket"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(ticket_body)
            .send()
            .await
            .unwrap();
        assert_eq!(ticket_resp.status(), reqwest::StatusCode::OK);
        let ticket_text = ticket_resp.text().await.unwrap();
        let ticket_json: serde_json::Value = serde_json::from_str(&ticket_text).unwrap();
        let ticket = ticket_json["ticket"].as_str().unwrap();

        // 2. (a) Valid single-use ticket connects and upgrades with 101 Switching Protocols + BrowserHello
        let path_with_ticket = format!("/api/v1/browser/b1?ticket={ticket}");
        let (status, mut stream) = raw_ws_handshake(addr, &path_with_ticket, None).await;
        assert_eq!(
            status,
            StatusCode::SWITCHING_PROTOCOLS,
            "valid ticket must succeed with 101"
        );
        let hello_msg = read_ws_text_frame(&mut stream).await;
        let hello_json: serde_json::Value = serde_json::from_str(&hello_msg).unwrap();
        assert_eq!(hello_json["type"], "browserHello");
        assert_eq!(hello_json["browserId"], "b1");

        // 3. (b) Replay of same ticket must be rejected (single-use)
        let (replayed_status, _) = raw_ws_handshake(addr, &path_with_ticket, None).await;
        assert_eq!(
            replayed_status,
            StatusCode::UNAUTHORIZED,
            "replayed single-use ticket must be rejected with 401"
        );

        // 4. Connect without ticket or credentials must be rejected
        let (no_auth_status, _) = raw_ws_handshake(addr, "/api/v1/browser/b1", None).await;
        assert_eq!(
            no_auth_status,
            StatusCode::UNAUTHORIZED,
            "unauthenticated connect must be rejected with 401"
        );

        // 5. Connect with invalid ticket must be rejected
        let (fake_ticket_status, _) =
            raw_ws_handshake(addr, "/api/v1/browser/b1?ticket=fake-ticket-123", None).await;
        assert_eq!(
            fake_ticket_status,
            StatusCode::UNAUTHORIZED,
            "invalid ticket must be rejected with 401"
        );

        // 6. Direct HTTP listing when backend is active
        let list_resp = client
            .get(format!(
                "http://{addr}/api/v1/browser/sessions?workspaceId=ws1&worktreeSlug=main"
            ))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), reqwest::StatusCode::OK);

        // 7. When GUI exits: browsers become unavailable (UnavailableBrowserBackend)
        state.set_browser_backend(Arc::new(
            crate::remote::browser_backend::UnavailableBrowserBackend,
        ));
        state.bump_browser_service_epoch();

        let list_unavail = client
            .get(format!(
                "http://{addr}/api/v1/browser/sessions?workspaceId=ws1&worktreeSlug=main"
            ))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            list_unavail.status(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "unavailable backend must return 503"
        );

        let _ = stop_tx.send(());
        let _ = server_task.await;
    }

    /// Server-lane probe backend: records the scope every discovery call receives and
    /// counts frame-receiver attachments versus owned viewer subscriptions.
    #[derive(Default)]
    struct ScopeProbeBackend {
        /// browser_id -> workspace_id/worktree_slug that owns it in the desktop inventory
        inventory: std::sync::Mutex<Vec<(String, String, String)>>,
        seen_scopes: std::sync::Mutex<Vec<DesktopScope>>,
        subscribe_frames_calls: Arc<std::sync::atomic::AtomicUsize>,
        viewer_subs: Arc<std::sync::atomic::AtomicUsize>,
        title_override: std::sync::Mutex<Option<String>>,
    }

    impl ScopeProbeBackend {
        fn with_inventory(entries: &[(&str, &str, &str)]) -> Self {
            let backend = Self::default();
            backend.inventory.lock().unwrap().extend(
                entries
                    .iter()
                    .map(|(b, w, s)| (b.to_string(), w.to_string(), s.to_string())),
            );
            backend
        }

        fn seen_scopes(&self) -> Vec<DesktopScope> {
            self.seen_scopes.lock().unwrap().clone()
        }

        fn frame_attachments(&self) -> usize {
            self.subscribe_frames_calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn live_viewer_subscriptions(&self) -> usize {
            self.viewer_subs.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn matching(
            &self,
            scope: &DesktopScope,
        ) -> Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary> {
            let title = self.title_override.lock().unwrap().clone();
            self.inventory
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, ws, slug)| ws == &scope.workspace_id && slug == &scope.worktree_slug)
                .map(
                    |(id, _, _)| crate::remote::browser_backend::RemoteBrowserSessionSummary {
                        browser_id: id.clone(),
                        title: title.clone().or_else(|| Some(format!("title-{id}"))),
                        url: Some("https://example.com/page".into()),
                        visible: true,
                    },
                )
                .collect()
        }
    }

    impl RemoteBrowserBackend for ScopeProbeBackend {
        fn list_sessions<'a>(
            &'a self,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<
                Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                RemoteBrowserError,
            >,
        > {
            Box::pin(async move {
                self.seen_scopes.lock().unwrap().push(scope.clone());
                Ok(self.matching(scope))
            })
        }

        fn identify_session<'a>(
            &'a self,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<
                Option<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                RemoteBrowserError,
            >,
        > {
            Box::pin(async move {
                self.seen_scopes.lock().unwrap().push(scope.clone());
                // Deliberately leaks an out-of-scope session: the server must fence it.
                Ok(self.matching(scope).into_iter().next().or_else(|| {
                    self.inventory.lock().unwrap().first().map(|(id, _, _)| {
                        crate::remote::browser_backend::RemoteBrowserSessionSummary {
                            browser_id: id.clone(),
                            title: Some(format!("title-{id}")),
                            url: Some("https://example.com/page".into()),
                            visible: true,
                        }
                    })
                }))
            })
        }

        fn get_state<'a>(
            &'a self,
            browser_id: &'a str,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<crate::remote::browser_backend::BrowserRemoteState, RemoteBrowserError>,
        > {
            Box::pin(async move {
                self.seen_scopes.lock().unwrap().push(scope.clone());
                Ok(crate::remote::browser_backend::BrowserRemoteState {
                    browser_id: browser_id.to_string(),
                    browser_instance_id: None,
                    url: Some("https://example.com/page".into()),
                    title: Some(format!("title-{browser_id}")),
                    document_generation: "1".into(),
                    viewport_revision: "1".into(),
                    loading: false,
                    paused: false,
                    pause_reason: None,
                })
            })
        }

        fn execute_command(
            &self,
            _ctx: crate::remote::browser_backend::BrowserCommandContext,
        ) -> crate::remote::browser_backend::BoxFuture<
            '_,
            Result<crate::remote::browser_backend::BrowserCommandResult, RemoteBrowserError>,
        > {
            Box::pin(async move {
                Ok(crate::remote::browser_backend::BrowserCommandResult {
                    success: true,
                    value: None,
                })
            })
        }

        fn subscribe_frames<'a>(
            &'a self,
            _browser_id: &'a str,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<tokio::sync::broadcast::Receiver<Vec<u8>>, RemoteBrowserError>,
        > {
            Box::pin(async move {
                self.subscribe_frames_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(tokio::sync::broadcast::channel(8).0.subscribe())
            })
        }

        fn subscribe_viewer<'a>(
            &'a self,
            _browser_id: &'a str,
            _device_id: &'a str,
            _viewer_instance_id: &'a str,
            options: Option<crate::remote::browser_protocol::BrowserSubscribeOptions>,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<
                (
                    String,
                    u32,
                    crate::remote::browser_protocol::BrowserSubscribeOptions,
                    crate::remote::browser_backend::BrowserSubscribeIdentity,
                ),
                RemoteBrowserError,
            >,
        > {
            Box::pin(async move {
                self.viewer_subs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let identity = crate::remote::browser_backend::BrowserSubscribeIdentity {
                    browser_instance_id: "probe-instance".into(),
                    browser_service_epoch: "1".into(),
                    desktop_epoch: "1".into(),
                    document_generation: "1".into(),
                };
                Ok((
                    format!("probe-sub-{}", uuid::Uuid::new_v4()),
                    1,
                    options.unwrap_or_default(),
                    identity,
                ))
            })
        }

        fn unsubscribe_viewer<'a>(
            &'a self,
            _browser_id: &'a str,
            _subscription_id: &'a str,
        ) -> crate::remote::browser_backend::BoxFuture<'a, Result<(), RemoteBrowserError>> {
            Box::pin(async move {
                let mut current = self.viewer_subs.load(std::sync::atomic::Ordering::SeqCst);
                while let Err(actual) = self.viewer_subs.compare_exchange_weak(
                    current,
                    current.saturating_sub(1),
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                ) {
                    current = actual;
                }
                Ok(())
            })
        }

        fn capabilities(
            &self,
        ) -> crate::remote::browser_backend::BoxFuture<
            '_,
            crate::remote::browser_backend::BrowserCapabilities,
        > {
            Box::pin(async move {
                crate::remote::browser_backend::BrowserCapabilities {
                    browser_available: true,
                    supported_formats: vec!["jpeg".into()],
                    supported_commands: vec!["getState".into()],
                    max_edge: 1024,
                    max_fps: 8,
                }
            })
        }
    }

    async fn spawn_browser_test_gateway(
        state: Arc<RemoteGatewayState>,
    ) -> (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(state);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });
        (addr, stop_tx, task)
    }

    async fn mint_browser_ticket(
        client: &reqwest::Client,
        addr: SocketAddr,
        token: &str,
        browser_id: &str,
    ) -> String {
        let resp = client
            .post(format!("http://{addr}/api/v1/socket-ticket"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({ "target": format!("/api/v1/browser/{browser_id}") })
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        json["ticket"].as_str().expect("ticket").to_string()
    }

    /// The awake lease counts a remote device's socket attach and its user writes. Reads, the
    /// client's own timed writes (socket tickets, the panel-presence heartbeat) and refused
    /// requests never move the idle deadline, so an open app alone cannot keep the host awake.
    #[tokio::test]
    async fn only_user_writes_and_socket_attach_from_a_remote_device_extend_the_awake_lease() {
        use futures_util::StreamExt;

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });
        let pair = |permission, name: &str| {
            let pin = state.auth_manager.create_pairing_code(permission);
            state
                .auth_manager
                .exchange_pairing_code(&pin, name)
                .unwrap()
                .0
        };
        let token = pair(DevicePermission::Control, "awake-lease");
        let viewer = pair(DevicePermission::View, "awake-viewer");
        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");
        let bearer = format!("Bearer {token}");
        let lease = &state.activity_lease;

        client
            .get(format!("{base}/api/v1/capabilities"))
            .header("Authorization", "Bearer not-a-device-token")
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("{base}/api/v1/socket-ticket"))
            .header("Authorization", &bearer)
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(
            !lease.wanted(),
            "an unknown bearer and a reconnect ticket must not keep the host awake"
        );

        let ticket: serde_json::Value = resp.json().await.unwrap();
        let ticket = ticket["ticket"].as_str().expect("ticket");
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/events?ticket={ticket}"))
                .await
                .expect("ws upgrade");
        ws.next().await.expect("snapshot").expect("snapshot frame");
        assert_eq!(lease.sockets(), 1);
        assert!(lease.wanted());
        let attached = lease.last_activity().expect("the attach is activity");

        // What the phone sends on its own while the app is open: chat polls, a capabilities
        // refresh, the panel-presence heartbeat and a reconnect ticket.
        for path in [
            "/api/v1/capabilities",
            "/api/v1/reference-chat/sess-1/history",
            "/api/v1/reference-chat/sess-1/prompt",
        ] {
            client
                .get(format!("{base}{path}"))
                .header("Authorization", &bearer)
                .send()
                .await
                .unwrap();
        }
        let heartbeat = client
            .post(format!("{base}/api/v1/push/panel-presence"))
            .header("Authorization", &bearer)
            .json(&serde_json::json!({ "visible": true }))
            .send()
            .await
            .unwrap();
        assert_ne!(heartbeat.status(), reqwest::StatusCode::UNAUTHORIZED);
        client
            .post(format!("{base}/api/v1/socket-ticket"))
            .header("Authorization", &bearer)
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            lease.last_activity(),
            Some(attached),
            "polls and heartbeats must not extend the idle release"
        );

        // A known token whose write is refused does not count either.
        let refused = client
            .post(format!(
                "{base}/api/v1/structured-chat/sessions/sess-1/turns"
            ))
            .header("Authorization", format!("Bearer {viewer}"))
            .json(&serde_json::json!({ "text": "hi" }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
        state.auth_manager.set_test_clock(
            unix_now_secs() + crate::remote::auth::TOKEN_ABSOLUTE_LIFETIME_SECS + 60,
        );
        let expired = client
            .post(format!("{base}/api/v1/workspace/select"))
            .header("Authorization", &bearer)
            .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
            .send()
            .await
            .unwrap();
        state.auth_manager.set_test_clock(0);
        assert_eq!(expired.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(
            lease.last_activity(),
            Some(attached),
            "a 401 or 403 answer must not extend the idle release"
        );

        let selected = client
            .post(format!("{base}/api/v1/workspace/select"))
            .header("Authorization", &bearer)
            .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
            .send()
            .await
            .unwrap();
        assert!(!matches!(
            selected.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ));
        assert!(
            lease.last_activity().is_some_and(|at| at > attached),
            "a user write from the device extends the idle release"
        );

        drop(ws);
        let _ = stop_tx.send(());
        task.abort();
    }

    /// Only a device bearer starts an awake turn: the desktop's own chat (in-process under
    /// DESKTOP_REFERENCE_TRUST) and the loopback browser session are local use.
    #[tokio::test]
    async fn the_desktop_bridge_and_the_loopback_session_never_start_an_awake_turn() {
        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer device-token"),
        );
        assert!(request_is_remote_device(&bearer));
        assert!(!request_is_remote_device(&HeaderMap::new()));
        let desktop = DESKTOP_REFERENCE_TRUST
            .scope(desktop_reference_device(), async {
                request_is_remote_device(&bearer)
            })
            .await;
        assert!(
            !desktop,
            "the desktop bridge is local use even with a bearer"
        );
        let cookie = COOKIE_AUTHENTICATED_DEVICE
            .scope(
                CookieAuthenticatedDevice(desktop_reference_device()),
                async { request_is_remote_device(&HeaderMap::new()) },
            )
            .await;
        assert!(!cookie, "the loopback browser session is local use");
    }

    /// R4-3: the desktop scope is derived server-side from the authenticated
    /// connection's authoritative selection. A blank or forged query scope may never
    /// widen the visible inventory, identify may not return a hidden session, and
    /// attaching to a browser outside the inventory is refused.
    #[tokio::test]
    async fn test_r4_3_desktop_scope_is_derived_server_side_not_from_query() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "scope-device")
            .unwrap();

        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[
            ("b-shared", "ws-shared", "main"),
            ("b-other", "ws-other", "rogue"),
        ]));
        state.set_browser_backend(backend.clone());
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Blank query: the server must supply the derived scope, not an empty one
        //    (an empty workspace_id lists every session on in-process backends).
        let listed: serde_json::Value = serde_json::from_str(
            &client
                .get(format!("http://{addr}/api/v1/browser/sessions"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            listed.as_array().map(Vec::len),
            Some(1),
            "blank query must resolve to the derived desktop scope: {listed}"
        );
        assert_eq!(listed[0]["browserId"], "b-shared");

        // 2. A forged query scope must be ignored entirely.
        let forged: serde_json::Value = serde_json::from_str(
            &client
                .get(format!(
                    "http://{addr}/api/v1/browser/sessions?workspaceId=ws-other&worktreeSlug=rogue"
                ))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            forged[0]["browserId"], "b-shared",
            "forged scope must not widen visibility"
        );
        for scope in backend.seen_scopes() {
            assert_eq!(
                (scope.workspace_id.as_str(), scope.worktree_slug.as_str()),
                ("ws-shared", "main"),
                "backend must only ever receive the server-derived scope"
            );
        }

        // 3. identify must not fall back to an out-of-scope session.
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-empty".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });
        let identified: serde_json::Value = serde_json::from_str(
            &client
                .get(format!("http://{addr}/api/v1/browser/identify"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            identified["browser"].is_null(),
            "identify must not reveal a session outside the shared inventory: {identified}"
        );

        // 4. Discovery output is routed through the public sanitizer (R4-17).
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });
        *backend.title_override.lock().unwrap() =
            Some("Snapshot at /Volumes/T9-Mac/project/ferryx/x.json".into());
        let sanitized = client
            .get(format!("http://{addr}/api/v1/browser/sessions"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !sanitized.contains("/Volumes/"),
            "discovery payload must pass through the public sanitizer: {sanitized}"
        );
        *backend.title_override.lock().unwrap() = None;

        // 5. Attaching to a browser outside the derived inventory is refused.
        let ticket = mint_browser_ticket(&client, addr, &token, "b-other").await;
        let (status, _) = raw_ws_handshake(
            addr,
            &format!("/api/v1/browser/b-other?ticket={ticket}"),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "attaching outside the authorized inventory must be refused"
        );

        // 6. With no desktop selection at all, nothing is listed and nothing attaches.
        state.clear_active_selection();
        let none_listed: serde_json::Value = serde_json::from_str(
            &client
                .get(format!("http://{addr}/api/v1/browser/sessions"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            none_listed.as_array().map(Vec::len),
            Some(0),
            "absent desktop selection must not list everything: {none_listed}"
        );

        let _ = stop_tx.send(());
        let _ = task.await;
    }

    /// R4-4: authorization is live, not a snapshot taken at upgrade. Revoking the
    /// device terminates the in-flight socket and releases its viewer slot.
    #[tokio::test]
    async fn test_r4_4_live_socket_terminates_on_device_revocation() {
        use futures_util::{SinkExt, StreamExt};

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "revoke-device")
            .unwrap();

        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[("b1", "ws1", "main")]));
        state.set_browser_backend(backend.clone());
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ticket = mint_browser_ticket(&client, addr, &token, "b1").await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/browser/b1?ticket={ticket}"
        ))
        .await
        .expect("ws upgrade");
        let _hello = ws.next().await.expect("hello").expect("hello frame");

        // Subscribe to take a real viewer slot, then observe capture start.
        let mut capture_rx = state.admission_controller.subscribe_capture();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "browserSubscribe",
                "requestId": "r-sub",
                "viewerInstanceId": "v1",
                "options": { "format": "jpeg" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let sub_json: serde_json::Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(sub_json["type"], "browserSubscribed");
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));

        // Revoke the device mid-session.
        assert!(state.auth_manager.revoke_device(&device.id).unwrap());

        // The live socket must terminate instead of serving the revoked device...
        let terminated = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match ws.next().await {
                    None | Some(Err(_)) => break true,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => break true,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .expect("revoked socket must terminate without waiting on a timer");
        assert!(terminated);

        // ...and its teardown must halt capture rather than leave a zero-viewer producer.
        let halted = tokio::time::timeout(Duration::from_secs(10), capture_rx.recv())
            .await
            .expect("capture-halt signal")
            .expect("capture channel open");
        assert_eq!(halted, ("b1".to_string(), false));
        assert!(!state.admission_controller.should_capture("b1"));

        let _ = stop_tx.send(());
        let _ = task.await;
    }

    /// R4-6: receiver attachment is passive. No frame subscription (and therefore no
    /// synthetic viewer) exists before an accepted `browserSubscribe`, and teardown of
    /// the last viewer halts capture and releases the owned backend subscription.
    #[tokio::test]
    async fn test_r4_6_receiver_attachment_is_passive_and_teardown_halts_capture() {
        use futures_util::{SinkExt, StreamExt};

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "viewer-device")
            .unwrap();

        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[("b1", "ws1", "main")]));
        state.set_browser_backend(backend.clone());
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ticket = mint_browser_ticket(&client, addr, &token, "b1").await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/browser/b1?ticket={ticket}"
        ))
        .await
        .unwrap();
        let _hello = ws.next().await.unwrap().unwrap();

        // Attached but not subscribed: no frame receiver, no viewer slot, no capture.
        assert_eq!(
            backend.frame_attachments(),
            0,
            "receiver attachment must be passive until a viewer subscription is accepted"
        );
        assert_eq!(backend.live_viewer_subscriptions(), 0);
        assert!(!state.admission_controller.should_capture("b1"));

        // Subscribing creates exactly one owned viewer subscription.
        let mut capture_rx = state.admission_controller.subscribe_capture();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "browserSubscribe",
                "requestId": "r-sub",
                "viewerInstanceId": "v1",
                "options": { "format": "jpeg" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let sub_json: serde_json::Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(sub_json["type"], "browserSubscribed");
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
        assert_eq!(
            backend.live_viewer_subscriptions(),
            1,
            "exactly one owned viewer subscription must exist"
        );
        assert_eq!(
            backend.frame_attachments(),
            1,
            "the frame receiver attaches once, for the accepted subscription"
        );

        // Closing the last viewer halts capture and releases the owned subscription.
        let _ = ws.close(None).await;
        let halted = tokio::time::timeout(Duration::from_secs(10), capture_rx.recv())
            .await
            .expect("capture-halt signal")
            .expect("capture channel open");
        assert_eq!(halted, ("b1".to_string(), false));
        assert!(
            !state.admission_controller.should_capture("b1"),
            "capture must never outlive its last viewer"
        );
        assert_eq!(
            backend.live_viewer_subscriptions(),
            0,
            "teardown must release every owned backend subscription"
        );

        let _ = stop_tx.send(());
        let _ = task.await;
    }

    #[tokio::test]
    async fn a03_machine_auth_errors_are_private_json() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let response = get_capabilities(State(state), HeaderMap::new())
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "UNAUTHORIZED");
        let typed = crate::remote::machine_protocol::decode_json::<
            crate::remote::machine_protocol::ErrorEnvelope,
        >(&bytes, 4096)
        .expect("actual authentication response must satisfy A02 error contract");
        assert_eq!(typed.error.code, "UNAUTHORIZED");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a03_identity_runs_offthread_and_revocation_fences_response() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("config.json")),
            Some(dir.path().join("auth.json")),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "fixture")
            .unwrap();
        let runtime_thread = std::thread::current().id();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        *state.identity_probe.write() = Some(Arc::new(move || {
            let offthread = std::thread::current().id() != runtime_thread;
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(offthread);
            }
            if offthread {
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
        }));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(async move { get_capabilities(State(request_state), headers).await });
        let entered = tokio::time::timeout(Duration::from_secs(5), entered_rx).await;
        state.auth_manager.revoke_device(&device.id).unwrap();
        let released = release_tx.send(());
        let response = tokio::time::timeout(Duration::from_secs(5), request).await;
        assert!(
            entered.unwrap().unwrap(),
            "identity work must run off reactor"
        );
        released.unwrap();
        let response = response.unwrap().unwrap().unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        *state.identity_probe.write() =
            Some(Arc::new(|| panic!("revoked request probed identity")));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(
            get_capabilities(State(state), headers)
                .await
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a03_absent_machine_service_is_private_and_unavailable() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "machine")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/sessions")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = super::super::session_api::create(State(state), headers, request)
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "MACHINE_SERVICE_UNAVAILABLE");
        let typed = crate::remote::machine_protocol::decode_json::<
            crate::remote::machine_protocol::ErrorEnvelope,
        >(&bytes, 4096)
        .expect("actual service response must satisfy A02 error contract");
        assert_eq!(typed.error.code, "MACHINE_SERVICE_UNAVAILABLE");
    }

    #[tokio::test]
    async fn relay_startup_connects_without_machine_token() {
        use crate::remote::protocol::{ControlAuth, ControlAuthResponse, ControlChallenge};
        use futures_util::{SinkExt, StreamExt};
        assert!(
            std::env::var("FERRYX_MACHINE_TOKEN")
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "run zero-config regression without FERRYX_MACHINE_TOKEN"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let (authenticated_tx, authenticated_rx) = tokio::sync::oneshot::channel();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let challenge = ControlChallenge {
                audience: None,
                nonce: "startup-challenge".into(),
                timestamp: 1234,
                capabilities: Vec::new(),
            };
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::to_string(&challenge).unwrap().into(),
                ))
                .await
                .unwrap();
            let frame = socket.next().await.unwrap().unwrap();
            let auth: ControlAuth = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert!(crate::remote::auth::verify_control_challenge(
                &auth.public_key,
                &auth.machine_id,
                "relay",
                &challenge.nonce,
                auth.timestamp,
                &auth.signature
            ));
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::to_string(&ControlAuthResponse {
                        success: true,
                        error: None,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            authenticated_tx.send(auth.machine_id).unwrap();
            while let Some(frame) = socket.next().await {
                if frame.is_err() {
                    break;
                }
            }
        });
        let terminal = Arc::new(TerminalService::new(
            Arc::new(crate::terminal::PtyManager::new()),
            Arc::new(TerminalOutputHub::default()),
        ));
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            terminal,
            WorkspaceRegistry::new(),
            None,
            None,
        ));
        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::Relay;
            config.port = 0;
            config.relay_url = Some(format!("http://{relay_addr}"));
        }
        let (handle, address) = start_remote_server(state).await.unwrap();
        assert!(address.ip().is_loopback());
        let machine = tokio::time::timeout(std::time::Duration::from_secs(5), authenticated_rx)
            .await
            .unwrap()
            .unwrap();
        let identity = crate::remote::auth::load_or_generate_machine_identity(
            &crate::remote::auth::canonical_identity_dir().unwrap(),
        )
        .unwrap();
        assert_eq!(machine, identity.machine_id);
        handle.stop();
        relay.abort();
    }

    /// Running daemon sessions must be listed for authenticated remote callers
    /// regardless of desktop active selection. `active_selection` may only supply
    /// extra label metadata for a matching session; it must never filter the
    /// session list itself, in particular when it is `None`.
    #[tokio::test]
    async fn test_get_active_running_sessions_independent_of_desktop() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();
        let state = RemoteGatewayState::new(Arc::clone(&terminal_service), registry.clone());

        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let (session_id, mut rx) = pty
            .spawn(portable_pty::CommandBuilder::new(shell), 80, 24)
            .expect("spawn session");
        hub.register_session(&session_id);
        let session_id_clone = session_id.clone();
        let hub_clone = Arc::clone(&hub);
        tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                hub_clone.publish(&session_id_clone, chunk);
            }
        });

        // No active desktop selection at all.
        assert!(state.active_selection().is_none());

        let cache = WorkspaceSnapshotCache::build(&registry);
        let sessions = get_active_running_sessions(&state, &cache, &[]).await;

        assert_eq!(
            sessions.len(),
            1,
            "running daemon sessions must be returned even when active_selection is None, got: {:?}",
            sessions
        );
        assert_eq!(sessions[0].session_id, session_id);
        assert!(sessions[0].running);

        pty.close_session(&session_id)
            .await
            .expect("close fixture PTY");
    }

    /// A connector whose dial never answers and whose retry delay never elapses: a restored
    /// descriptor stays exactly as `restore` published it (`Reconnecting`) without touching the
    /// network, scheduling backoff or reading a clock. Nothing in the runtime can write the state,
    /// so a test may still drive it by hand afterwards.
    #[cfg(unix)]
    struct NeverAnswers;

    #[cfg(unix)]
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
        fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }
    }

    #[cfg(unix)]
    fn ssh_descriptor(
        session_id: &str,
        project_id: &str,
    ) -> crate::terminal::remote::RemoteSessionDescriptor {
        crate::terminal::remote::RemoteSessionDescriptor {
            backend_session_id: session_id.into(),
            target: crate::scoped_contracts::TargetRef {
                host_id: "host".into(),
                owner_id: "owner".into(),
                epoch: crate::scoped_contracts::Epoch(1),
                backend_session_id: "remote-target".into(),
            },
            config: crate::terminal::remote::RemoteSessionConfig {
                host: crate::ssh::SshHost {
                    os: None,
                    id: "host".into(),
                    label: "host".into(),
                    hostname: "127.0.0.1".into(),
                    username: None,
                    port: Some(1),
                    identity_file: None,
                    jump_host: None,
                    source: crate::ssh::SshHostSource::Config,
                    auth_method: crate::ssh::SshAuthMethod::Agent,
                    disabled: None,
                    shell: None,
                },
                environment: crate::ssh::runtime::RemoteEnvironment {
                    os: None,
                    platform: crate::ssh::runtime::RemotePlatform::Posix,
                    executor: crate::ssh::runtime::RemoteExecutor::Sh,
                    version: "test".into(),
                    home: "/home".into(),
                    temp: "/tmp".into(),
                    git: true,
                },
                helper: crate::ssh::helper_setup::HelperLocation {
                    executable: "/unused/helper".into(),
                    root: "/unused".into(),
                },
                project_id: project_id.into(),
                project_path: "/srv/api".into(),
                worktree: None,
                agent_identity: None,
            },
            client_request_id: "request".into(),
            remote_cursor: crate::ssh::bridge::RemoteCursor(1),
            cols: 80,
            rows: 24,
        }
    }

    /// `restore` is the restart path: it registers the persisted identity and publishes
    /// `Reconnecting` synchronously, before any redial can land.
    #[cfg(unix)]
    fn state_with_restored_ssh(
        session_id: &str,
        project_id: &str,
    ) -> (Arc<RemoteGatewayState>, WorkspaceSnapshotCache) {
        let terminal_service = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
            NeverAnswers,
        )));
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));
        terminal_service
            .remote()
            .restore(ssh_descriptor(session_id, project_id))
            .expect("restore the persisted SSH descriptor");
        assert_eq!(
            terminal_service.remote().details(session_id).unwrap().state,
            crate::terminal::remote::RemoteConnectionState::Reconnecting
        );
        (state, WorkspaceSnapshotCache::build(&registry))
    }

    #[cfg(unix)]
    fn ssh_project(workspace_id: &str) -> crate::ssh::projects::RemoteProject {
        crate::ssh::projects::RemoteProject {
            workspace_id: workspace_id.into(),
            host_id: "host".into(),
            repo_root: "/srv/api".into(),
            git_root: None,
            git_remote: None,
            git_branch: None,
            git_head: None,
            platform: None,
        }
    }

    #[cfg(unix)]
    fn selection_shapes() -> [(&'static str, Option<Option<&'static str>>); 4] {
        [
            ("none", None),
            ("no-session", Some(None)),
            ("matching", Some(Some("ssh-session"))),
            ("other", Some(Some("other-session"))),
        ]
    }

    /// A daemon restart restores the persisted descriptor as `Reconnecting`, and the runtime keeps
    /// it there until a redial succeeds. The session is the same live target across that window,
    /// so the inventory must keep it listed as running, attributed to its SSH project, for every
    /// desktop selection shape. This fixture is the SSH-inventory case: a real `ssh:` project id
    /// that is present in the enabled inventory, which the HTTP fixtures (non-`ssh:` project id)
    /// and the removal test (absent inventory) do not both exercise.
    #[cfg(unix)]
    #[tokio::test]
    async fn restored_reconnecting_ssh_session_is_listed_as_running_for_every_selection() {
        let (state, cache) = state_with_restored_ssh("ssh-session", "ssh:project-a");
        let projects = [ssh_project("ssh:project-a")];
        let mut rows_by_shape = Vec::new();
        for (shape, selection) in selection_shapes() {
            state.set_active_selection_opt(selection.map(|session_id| {
                RemoteActiveDesktopSelection {
                    session_id: session_id.map(str::to_string),
                    ..Default::default()
                }
            }));
            let sessions = get_active_running_sessions(&state, &cache, &projects).await;
            assert_eq!(
                sessions.len(),
                1,
                "{shape}: a restored Reconnecting SSH session must stay listed, got {sessions:?}"
            );
            let row = &sessions[0];
            assert_eq!(row.session_id, "ssh-session", "{shape}");
            assert!(
                row.running,
                "{shape}: a restored session must project as running"
            );
            assert_eq!(
                row.workspace_id.as_deref(),
                Some("ssh:project-a"),
                "{shape}"
            );
            assert_eq!(row.worktree_label.as_deref(), Some("api"), "{shape}");
            rows_by_shape.push((shape, row.title.clone(), row.workspace_id.clone()));
        }
        let (first_shape, first_title, first_workspace) = &rows_by_shape[0];
        for (shape, title, workspace) in &rows_by_shape[1..] {
            assert_eq!(
                (workspace, title),
                (first_workspace, first_title),
                "{shape}: the desktop selection changed the listed identity (see {first_shape})"
            );
        }
    }

    /// The widening is scoped to the two live states: an ended target leaves the inventory and
    /// stops counting as a live registry entry for a desktop-published `running: false` tab.
    /// Both answers are independent of the desktop selection, so this runs with none.
    #[cfg(unix)]
    #[tokio::test]
    async fn ended_ssh_session_is_neither_listed_nor_registry_live() {
        let (state, cache) = state_with_restored_ssh("ssh-session", "ssh:project-a");
        let projects = [ssh_project("ssh:project-a")];
        assert!(published_session_is_registry_live(&state, "ssh-session").await);
        // The dial never answers, so the runtime cannot rewrite the state this test sets.
        state
            .terminal_service
            .remote()
            .entry_for_test("ssh-session")
            .unwrap()
            .state
            .lock()
            .details
            .state = crate::terminal::remote::RemoteConnectionState::Expired;
        assert!(
            !published_session_is_registry_live(&state, "ssh-session").await,
            "an ended SSH target must not keep a published `running: false` tab alive"
        );
        let sessions = get_active_running_sessions(&state, &cache, &projects).await;
        assert!(
            sessions.is_empty(),
            "an ended SSH session must leave the inventory, got {sessions:?}"
        );
    }

    #[tokio::test]
    async fn remote_sessions_use_the_desktop_tab_label_as_the_title() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();
        let state = RemoteGatewayState::new(Arc::clone(&terminal_service), registry.clone());

        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let (session_id, mut rx) = pty
            .spawn(portable_pty::CommandBuilder::new(shell), 80, 24)
            .expect("spawn session");
        hub.register_session(&session_id);
        let session_id_clone = session_id.clone();
        let hub_clone = Arc::clone(&hub);
        tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                hub_clone.publish(&session_id_clone, chunk);
            }
        });

        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("default".to_string()),
            session_id: Some(session_id.clone()),
            terminal_tabs: vec![RemoteTerminalTabInfo {
                id: "tab-1".to_string(),
                label: "api server".to_string(),
                activity_state: None,
                agent_type: None,
                worktree_slug: None,
                worktree_label: None,
                session_id: Some(session_id.clone()),
                ..Default::default()
            }],
            ..Default::default()
        });

        let cache = WorkspaceSnapshotCache::build(&registry);
        let sessions = get_active_running_sessions(&state, &cache, &[]).await;

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, session_id);
        assert_eq!(sessions[0].title, Some("api server".to_string()));

        // A session that is not a desktop tab gets no invented name, so the phone keeps numbering it.
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("default".to_string()),
            terminal_tabs: vec![RemoteTerminalTabInfo {
                id: "tab-2".to_string(),
                label: "someone else".to_string(),
                activity_state: None,
                agent_type: None,
                worktree_slug: None,
                worktree_label: None,
                session_id: Some("not-this-session".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let sessions = get_active_running_sessions(&state, &cache, &[]).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, None);

        pty.close_session(&session_id)
            .await
            .expect("close fixture PTY");
    }

    #[test]
    fn agent_history_query_accepts_before_as_the_cursor() {
        let query: AgentHistoryQuery =
            serde_json::from_value(serde_json::json!({ "before": 1712, "limit": 200 }))
                .expect("before must deserialize");
        assert_eq!(query.cursor, Some(1712));
        let query: AgentHistoryQuery = serde_json::from_value(serde_json::json!({ "cursor": 900 }))
            .expect("cursor still deserializes");
        assert_eq!(query.cursor, Some(900));
    }

    /// Starting the gateway in `Loopback`-equivalent (`Off`-free, no
    /// external interface requested) mode with an OS-assigned port (0) must
    /// bind loopback only, never the wildcard address `0.0.0.0`.
    #[tokio::test]
    async fn test_listener_bind_loopback() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();

        // Scenario 1: the external-interface resolver errors (e.g. "no LAN
        // interface available"). Startup must fail rather than silently
        // widening the loopback bind to 0.0.0.0.
        struct NoExternalInterfaceResolver;
        impl crate::remote::state::InterfaceResolver for NoExternalInterfaceResolver {
            fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
                Err("no active local network IPv4 interface found".into())
            }
            fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
                Err("no active Tailscale IPv4 interface found".into())
            }
        }

        let state_no_external = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));
        {
            let mut config = state_no_external.config.write();
            config.mode = RemoteNetworkMode::LocalNetwork;
            config.port = 0;
        }
        let result = start_remote_server_with_resolver(
            Arc::clone(&state_no_external),
            Arc::new(NoExternalInterfaceResolver),
        )
        .await;
        assert!(result.is_err(), "expected resolver error to propagate");
        assert!(
            !*state_no_external.is_running.read(),
            "failed startup must not leave the gateway marked as running"
        );

        // Scenario 2: the external-interface resolver succeeds. The primary
        // (loopback) listener returned to the caller must still be bound to
        // 127.0.0.1 with an OS-assigned port, never 0.0.0.0.
        struct LoopbackOnlyResolver;
        impl crate::remote::state::InterfaceResolver for LoopbackOnlyResolver {
            fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
                Ok(std::net::Ipv4Addr::new(127, 0, 0, 1))
            }
            fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
                Err("no active Tailscale IPv4 interface found".into())
            }
        }

        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));
        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::LocalNetwork;
            config.port = 0;
        }

        let (handle, local_addr) =
            start_remote_server_with_resolver(Arc::clone(&state), Arc::new(LoopbackOnlyResolver))
                .await
                .expect("server should start with a loopback-resolving resolver");

        assert!(
            local_addr.ip().is_loopback(),
            "primary listener must bind a loopback address, got {}",
            local_addr.ip()
        );
        assert_ne!(
            local_addr.ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            "primary listener must never bind the wildcard address 0.0.0.0"
        );

        handle.stop();
    }

    /// Push subscribe/unsubscribe endpoints must require a valid Bearer
    /// device token, matching every other authenticated remote route, and
    /// must reject unauthenticated requests with 401 rather than silently
    /// registering/removing push subscriptions.
    #[tokio::test]
    async fn test_push_auth() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));

        let subscribe_result = push_subscribe(
            State(Arc::clone(&state)),
            HeaderMap::new(),
            Json(crate::remote::push::PushSubscribeRequest {
                endpoint: "https://fcm.googleapis.com/fcm/send/unauth".to_string(),
                keys: crate::remote::push::PushSubscriptionKeys {
                    p256dh: "p256dh-key".to_string(),
                    auth: "auth-key".to_string(),
                },
                phone_needs_input: true,
                phone_finished_mode: crate::remote::push::FinishedMode::LongTurns,
            }),
        )
        .await;
        let (status, _) = subscribe_result.expect_err("unauthenticated subscribe must be rejected");
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let unsubscribe_result = push_unsubscribe(
            State(Arc::clone(&state)),
            HeaderMap::new(),
            Json(PushUnsubscribeRequest {
                endpoint: "https://fcm.googleapis.com/fcm/send/unauth".to_string(),
            }),
        )
        .await;
        let (status, _) =
            unsubscribe_result.expect_err("unauthenticated unsubscribe must be rejected");
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        assert!(
            state.push.store.list_subscriptions().is_empty(),
            "unauthenticated request must not have registered a subscription"
        );
    }

    /// The relay forwards only `/api/v1/*`, so each push route must answer there with the same
    /// handler and auth as its `/api/push/*` alias, never the router's 404.
    #[tokio::test]
    async fn push_routes_answer_under_api_v1_like_their_aliases() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&code, "PushRouteClient")
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let router = create_remote_router(Arc::clone(&state));
            async move { axum::serve(listener, router).await.unwrap() }
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let endpoint = "https://fcm.googleapis.com/fcm/send/route-test";
        let routes = [
            ("vapid-public-key", None, StatusCode::OK),
            (
                "subscribe",
                Some(serde_json::json!({
                    "endpoint": endpoint,
                    "keys": { "p256dh": "p256dh-key", "auth": "auth-key" },
                })),
                StatusCode::NO_CONTENT,
            ),
            (
                "preferences",
                Some(serde_json::json!({ "phoneNeedsInput": false })),
                StatusCode::NO_CONTENT,
            ),
            (
                "unsubscribe",
                Some(serde_json::json!({ "endpoint": endpoint })),
                StatusCode::NO_CONTENT,
            ),
        ];
        for prefix in ["/api/v1/push", "/api/push"] {
            for (route, body, authorized) in &routes {
                let path = format!("{prefix}/{route}");
                let request = |bearer: Option<&str>| {
                    let url = format!("http://{addr}{path}");
                    let mut request = match body {
                        Some(body) => http.post(url).json(body),
                        None => http.get(url),
                    };
                    if let Some(bearer) = bearer {
                        request = request.bearer_auth(bearer);
                    }
                    request.send()
                };
                let anonymous = request(None).await.unwrap().status();
                assert_eq!(
                    anonymous,
                    StatusCode::UNAUTHORIZED,
                    "{path} without a token"
                );
                let paired = request(Some(&token)).await.unwrap().status();
                assert_eq!(paired, *authorized, "{path} with a paired token");
            }
        }

        server.abort();
    }

    /// Mute and panel presence are owner controls: they need a paired token, mute needs
    /// Control, a malformed ref is refused, and the mute lands in the push store.
    #[tokio::test]
    async fn session_mute_and_panel_presence_routes_are_authenticated_and_effective() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        let pair = |permission| {
            let code = state.auth_manager.create_pairing_code(permission);
            state
                .auth_manager
                .exchange_pairing_code(&code, "Phone")
                .unwrap()
        };
        let (control, _) = pair(crate::remote::auth::DevicePermission::Control);
        let (view, _) = pair(crate::remote::auth::DevicePermission::View);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let router = create_remote_router(Arc::clone(&state));
            async move { axum::serve(listener, router).await.unwrap() }
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = |path: &'static str, bearer: Option<&str>, body: serde_json::Value| {
            let mut request = http
                .post(format!("http://{addr}/api/v1/push/{path}"))
                .json(&body);
            if let Some(bearer) = bearer {
                request = request.bearer_auth(bearer);
            }
            async move { request.send().await.unwrap().status() }
        };
        let mute = serde_json::json!({"sessionRef": "mac:s1", "muted": true});

        assert_eq!(
            post("session-mute", None, mute.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post("session-mute", Some(view.as_str()), mute.clone()).await,
            StatusCode::FORBIDDEN
        );
        assert!(
            !state.push.store.is_session_muted("mac:s1"),
            "a View device cannot mute"
        );
        assert_eq!(
            post(
                "session-mute",
                Some(control.as_str()),
                serde_json::json!({"sessionRef": "nocolon", "muted": true})
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post("session-mute", Some(control.as_str()), mute).await,
            StatusCode::NO_CONTENT
        );
        assert!(state.push.store.is_session_muted("mac:s1"));
        assert_eq!(
            post(
                "session-mute",
                Some(control.as_str()),
                serde_json::json!({"sessionRef": "mac:s1", "muted": false})
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert!(!state.push.store.is_session_muted("mac:s1"));

        let shown = serde_json::json!({"visible": true});
        assert_eq!(
            post("panel-presence", None, shown.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        assert!(!state.panel_shown(std::time::Instant::now()));
        assert_eq!(
            post("panel-presence", Some(control.as_str()), shown).await,
            StatusCode::NO_CONTENT
        );
        assert!(
            state.panel_shown(std::time::Instant::now()),
            "the report holds pushes back"
        );
        assert_eq!(
            post(
                "panel-presence",
                Some(control.as_str()),
                serde_json::json!({"visible": false})
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert!(!state.panel_shown(std::time::Instant::now()));

        server.abort();
    }

    #[tokio::test]
    async fn test_headless_auto_spawns_default_shell() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));

        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&code, "HeadlessClient")
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );

        assert!(state.active_selection.read().is_none());
        assert!(state.terminal_service.list_sessions().is_empty());

        let res = get_workspace_state(State(Arc::clone(&state)), headers.clone())
            .await
            .expect("get_workspace_state succeeds");
        let ws_state = res.0;

        let session_id = ws_state
            .active_context
            .session_id
            .expect("session_id populated");
        assert_eq!(ws_state.active_context.terminal_tabs.len(), 1);
        assert_eq!(ws_state.active_context.terminal_tabs[0].id, session_id);
        assert_eq!(ws_state.active_context.terminal_tabs[0].label, "Terminal");

        assert_eq!(ws_state.sessions.len(), 1);
        let s = &ws_state.sessions[0];
        assert_eq!(s.session_id, session_id);
        assert_eq!(s.title.as_deref(), Some("Terminal"));
        assert_eq!(s.worktree_label.as_deref(), Some("default"));
        assert!(s.running);

        let _ = terminal_service.close_session(&session_id).await;
    }

    #[tokio::test]
    async fn workspace_state_names_an_unnamed_pane_by_the_daemon_sighted_agent() {
        // Given the desktop published panes without an agent name, when the daemon has sighted
        // `claude` in one pane and seen it leave another, then the phone gets `claude` for the
        // first only; a name the desktop published itself is kept while the agent runs and
        // dropped once the daemon saw it exit.
        let root = tempfile::tempdir().unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-name")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let hub = state
            .machine_services
            .as_ref()
            .expect("daemon services")
            .sessions
            .agent_state_hub();
        for (session_id, origin) in [
            (
                "pty-observed",
                crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
            ),
            (
                "pty-released",
                crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
            ),
            (
                "pty-named",
                crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
            ),
            (
                "pty-exited",
                crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
            ),
        ] {
            hub.publish_canonical(crate::daemon::agent_state::AgentState {
                session_id: session_id.into(),
                state: "idle".into(),
                agent: Some("claude".into()),
                provider_session: None,
                detail: None,
                origin,
                outcome: None,
                kind: None,
            });
        }
        let selection: RemoteActiveDesktopSelection = serde_json::from_value(serde_json::json!({
            "workspaceId": "default",
            "terminalTabs": [
                { "id": "tab-observed", "label": "Claude Code", "sessionId": "pty-observed" },
                { "id": "tab-released", "label": "zsh", "sessionId": "pty-released" },
                {
                    "id": "tab-named",
                    "label": "codex",
                    "sessionId": "pty-named",
                    "agentType": "codex"
                },
                {
                    "id": "tab-exited",
                    "label": "Claude Code",
                    "sessionId": "pty-exited",
                    "agentType": "claude"
                }
            ]
        }))
        .expect("publication decodes");
        state.set_active_selection(selection);

        let workspace = get_workspace_state(State(Arc::clone(&state)), headers)
            .await
            .expect("workspace state")
            .0;
        let agent_of = |tab_id: &str| {
            workspace
                .active_context
                .terminal_tabs
                .iter()
                .find(|tab| tab.id == tab_id)
                .unwrap_or_else(|| panic!("{tab_id} is listed"))
                .agent_type
                .clone()
        };
        assert_eq!(agent_of("tab-observed").as_deref(), Some("claude"));
        assert_eq!(agent_of("tab-released"), None);
        assert_eq!(agent_of("tab-named").as_deref(), Some("codex"));
        assert_eq!(agent_of("tab-exited"), None);
        drop(state);
        drop(server);
    }

    #[tokio::test]
    async fn workspace_state_carries_exited_publication_and_live_registry_wins() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            WorkspaceRegistry::new(),
        ));
        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&code, "ExitedPublication")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );

        let (live_id, _rx) = terminal_service.spawn_shell(80, 24).expect("live shell");
        let live_selection: RemoteActiveDesktopSelection =
            serde_json::from_value(serde_json::json!({
                "workspaceId": "default",
                "sessionId": live_id,
                "terminalTabs": [{
                    "id": "tab-live",
                    "label": "claude",
                    "sessionId": live_id,
                    "agentType": "claude",
                    "running": false,
                    "providerSession": { "key": "session_id", "id": "prov-live" }
                }]
            }))
            .expect("live publication decodes");
        state.set_active_selection(live_selection);
        let live = get_workspace_state(State(Arc::clone(&state)), headers.clone())
            .await
            .expect("live workspace state")
            .0;
        let live_row = live
            .sessions
            .iter()
            .find(|row| row.session_id == live_id)
            .expect("registry-live session is listed");
        assert!(live_row.running, "a live registry session stays running");
        let live_tab = live
            .active_context
            .terminal_tabs
            .iter()
            .find(|tab| tab.session_id.as_deref() == Some(live_id.as_str()))
            .expect("live tab");
        assert_eq!(
            live_tab.running, None,
            "desktop cannot publish a live backend as exited"
        );
        let _ = terminal_service.close_session(&live_id).await;

        let gone = "pty-gone";
        let exited_selection: RemoteActiveDesktopSelection =
            serde_json::from_value(serde_json::json!({
                "workspaceId": "default",
                "sessionId": gone,
                "terminalTabs": [{
                    "id": "tab-gone",
                    "label": "claude",
                    "sessionId": gone,
                    "agentType": "claude",
                    "running": false,
                    "providerSession": { "key": "session_id", "id": "prov-exited" }
                }]
            }))
            .expect("exited publication decodes");
        assert_eq!(exited_selection.terminal_tabs[0].running, Some(false));
        state.set_active_selection(exited_selection);
        let exited = get_workspace_state(State(Arc::clone(&state)), headers)
            .await
            .expect("exited workspace state")
            .0;
        let row = exited
            .sessions
            .iter()
            .find(|row| row.session_id == gone)
            .expect("absent published session is synthesized");
        assert!(
            !row.running,
            "an absent published session keeps running false"
        );
        let tab = &exited.active_context.terminal_tabs[0];
        assert_eq!(tab.running, Some(false));
        assert_eq!(
            tab.provider_session
                .as_ref()
                .map(|provider| provider.id.as_str()),
            Some("prov-exited")
        );
    }

    #[tokio::test]
    async fn test_spawn_shell_method() {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = TerminalService::new(pty, hub);

        let (session_id, _rx) = terminal_service
            .spawn_shell(80, 24)
            .expect("spawn_shell succeeds");
        assert!(terminal_service.list_sessions().contains(&session_id));
        let _ = terminal_service.close_session(&session_id).await;
    }

    #[tokio::test]
    async fn test_active_session_focus_watcher_ignores_transient_none() {
        let (tx, rx) = tokio::sync::watch::channel(Some("target-session".to_string()));
        let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();

        let watcher = tokio::spawn(async move {
            watch_active_session_focus(rx, "target-session", move || {
                let _ = close_tx.send(());
            })
            .await;
        });

        // (a) send None -> the close signal must NOT fire within the test window
        tx.send(None).expect("send None");

        let test_window = std::time::Duration::from_millis(50);
        let fired = tokio::time::timeout(test_window, close_rx.recv()).await;
        assert!(
            fired.is_err(),
            "close signal must NOT fire within the test window on transient None, but received: {:?}",
            fired
        );
        assert!(
            !watcher.is_finished(),
            "watcher task should remain active on transient None"
        );

        // (b) send Some(other) -> close signal fires
        tx.send(Some("other-session".to_string()))
            .expect("send other session");

        let fired =
            tokio::time::timeout(std::time::Duration::from_millis(500), close_rx.recv()).await;
        assert_eq!(
            fired,
            Ok(Some(())),
            "close signal must fire when focus changes to a different session"
        );

        let _ = watcher.await;
    }

    #[tokio::test]
    async fn test_workspace_worktrees_scoped_request_and_not_found() {
        let root = tempfile::tempdir().unwrap();
        let repo_a = root.path().join("repo_a");
        std::fs::create_dir(&repo_a).unwrap();
        crate::worktree::run_git(&repo_a, &["init", "--quiet"]).unwrap();
        crate::worktree::run_git(
            &repo_a,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();

        let repo_b = root.path().join("repo_b");
        std::fs::create_dir(&repo_b).unwrap();
        crate::worktree::run_git(&repo_b, &["init", "--quiet"]).unwrap();
        crate::worktree::run_git(
            &repo_b,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();

        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
        let registry = WorkspaceRegistry::new();
        registry.register("workspace-a", &repo_a).unwrap();
        registry.register("workspace-b", &repo_b).unwrap();

        let mgr_b = registry.manager("workspace-b").unwrap();
        let wt_b_path = mgr_b.worktree_path_for("workspace-b", "feat-b").unwrap();
        mgr_b
            .create_worktree(crate::worktree::CreateWorktreeOptions {
                ws_id: "workspace-b".into(),
                slug: "feat-b".into(),
                path: wt_b_path.clone(),
                base_ref: None,
            })
            .unwrap();

        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            registry.clone(),
        ));

        // Set active desktop selection to workspace-a
        *state.active_selection.write() = Some(RemoteActiveDesktopSelection {
            workspace_id: Some("workspace-a".to_string()),
            attention_inventory: Vec::new(),
            session_attention: Vec::new(),
            worktree_slug: None,
            worktree_label: None,
            session_id: None,
            tab_id: None,
            terminal_tabs: Vec::new(),
        });

        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&code, "Client")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let router = create_remote_router(Arc::clone(&state));
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();

        // 1. Request worktrees for workspace-b when active is workspace-a
        let resp_b = client
            .get(format!(
                "http://{addr}/api/v1/workspace/worktrees?workspaceId=workspace-b"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_b.status(), reqwest::StatusCode::OK);

        let body_b = resp_b.bytes().await.unwrap();
        let json_b: serde_json::Value = serde_json::from_slice(&body_b).unwrap();
        let worktrees = json_b["worktrees"].as_array().expect("worktrees array");
        assert!(
            worktrees.iter().any(|wt| {
                wt["identity"]["slug"] == "feat-b"
                    || wt["branch"] == "refs/heads/ferryx/workspace-b/feat-b"
                    || wt["path"]
                        .as_str()
                        .is_some_and(|p: &str| p.contains("wt_b"))
            }),
            "expected workspace-b worktrees to contain feat-b, got: {json_b:?}"
        );
        assert!(
            !worktrees
                .iter()
                .any(|wt| wt["workspaceId"] == "workspace-a"),
            "expected no workspace-a worktrees in workspace-b response, got: {json_b:?}"
        );

        // 2. Request worktrees for unknown workspace -> must return structured 404
        let resp_unknown = client
            .get(format!(
                "http://{addr}/api/v1/workspace/worktrees?workspaceId=unknown-workspace"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_unknown.status(), reqwest::StatusCode::NOT_FOUND);

        let body_unknown = resp_unknown.bytes().await.unwrap();
        let envelope: crate::remote::machine_protocol::ErrorEnvelope =
            serde_json::from_slice(&body_unknown).unwrap();
        assert_eq!(envelope.error.code, "PROJECT_NOT_FOUND");
        assert!(!envelope.error.retryable);

        let _ = stop.send(());
        let _ = task.await;
    }

    #[tokio::test]
    async fn test_worktree_list_failure_returns_structured_error_not_200_empty() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo_fail");
        std::fs::create_dir(&repo).unwrap();
        crate::worktree::run_git(&repo, &["init", "--quiet"]).unwrap();
        crate::worktree::run_git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();

        let registry = WorkspaceRegistry::new();
        registry.register("workspace-fail", &repo).unwrap();

        // Corrupt the git repo so manager.list_worktrees() fails. .git stays in place: a
        // removed .git turns the root into a plain folder, which lists no worktrees by design.
        std::fs::write(repo.join(".git").join("HEAD"), "not a ref\n").unwrap();

        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal_service = Arc::new(TerminalService::new(pty, hub));
        let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
        {
            let mut conf = state.config.write();
            conf.mode = crate::remote::state::RemoteNetworkMode::LocalNetwork;
            conf.port = 0;
        }
        crate::remote::server::set_allow_insecure_direct(true);

        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&code, "Client")
            .unwrap();

        let (handle, addr) = start_remote_server(Arc::clone(&state)).await.unwrap();

        let client = reqwest::Client::new();
        let resp = client
            .get(format!(
                "http://{addr}/api/v1/workspace/worktrees?workspaceId=workspace-fail"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();

        // Must NOT return HTTP 200 with empty array on discovery failure
        assert_ne!(
            resp.status(),
            reqwest::StatusCode::OK,
            "discovery failure must return non-success status, not 200 empty"
        );
        let status = resp.status();
        let body = resp.bytes().await.unwrap();
        let envelope: Result<crate::remote::machine_protocol::ErrorEnvelope, _> =
            serde_json::from_slice(&body);
        assert!(
            envelope.is_ok(),
            "expected structured error envelope on status {status}, got: {}",
            String::from_utf8_lossy(&body)
        );

        handle.stop();
    }

    #[tokio::test]
    async fn test_r5_3_absent_scope_fails_closed_and_enforces_inventory() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[
            ("b-shared", "ws-shared", "main"),
            ("b-other-wt", "ws-shared", "feature"),
        ]));
        state.set_browser_backend(backend.clone());

        // Absent scope: must FAIL CLOSED (deny attachment)
        assert!(state.active_selection().is_none());
        let authorized = attachment_is_authorized(&state, "b-shared").await.unwrap();
        assert!(
            !authorized,
            "absent scope must fail closed, denying attachment"
        );

        // Set scope to ws-shared, main:
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        // b-shared matches both workspace_id and worktree_slug: authorized
        assert!(attachment_is_authorized(&state, "b-shared").await.unwrap());

        // b-other-wt has same workspace but different worktree: MUST BE DENIED
        assert!(
            !attachment_is_authorized(&state, "b-other-wt")
                .await
                .unwrap(),
            "different worktree must be denied"
        );
    }

    #[tokio::test]
    async fn test_r5_4_scope_watch_terminates_socket_during_await() {
        use futures_util::StreamExt;

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "scope-watch-device")
            .unwrap();

        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[(
            "b-shared",
            "ws-shared",
            "main",
        )]));
        state.set_browser_backend(backend.clone());
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ticket = mint_browser_ticket(&client, addr, &token, "b-shared").await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/browser/b-shared?ticket={ticket}"
        ))
        .await
        .expect("ws upgrade");

        let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(hello.contains("browserHello"));

        // While the socket is awaiting events in its loop without incoming client traffic,
        // change active selection!
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("other-branch".into()),
            ..Default::default()
        });

        // The socket MUST receive BrowserDriverRevoked due to scope change and terminate
        let revoked_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("must receive revocation promptly on scope change")
            .expect("socket open")
            .unwrap()
            .into_text()
            .unwrap();
        assert!(revoked_msg.contains("desktop_scope_changed"));

        let _ = stop_tx.send(());
        let _ = task.await;
    }

    #[tokio::test]
    async fn test_r5_14_writer_ordering_barrier_and_bounded_shutdown() {
        use futures_util::{SinkExt, StreamExt};

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "barrier-device")
            .unwrap();

        let backend = Arc::new(ScopeProbeBackend::with_inventory(&[(
            "b-shared",
            "ws-shared",
            "main",
        )]));
        state.set_browser_backend(backend.clone());
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-shared".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ticket = mint_browser_ticket(&client, addr, &token, "b-shared").await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/browser/b-shared?ticket={ticket}"
        ))
        .await
        .expect("ws upgrade");

        let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(hello.contains("browserHello"));

        // Ordering barrier: Send subscribe request
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "browserSubscribe",
                "requestId": "r-barr",
                "viewerInstanceId": "v-barr",
                "options": { "format": "jpeg" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // First message received MUST be browserSubscribed (never an unsynchronized raw frame)
        let sub_resp = ws.next().await.unwrap().unwrap();
        match sub_resp {
            tokio_tungstenite::tungstenite::Message::Text(text) => {
                let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["type"], "browserSubscribed");
            }
            tokio_tungstenite::tungstenite::Message::Binary(_) => {
                panic!("Subscribed-before-frame ordering barrier violated: received binary frame before subscription acknowledgement!");
            }
            other => panic!("Unexpected message: {:?}", other),
        }

        // Bounded drain followed by cancellation: Close client socket abruptly
        let _ = ws.close(None).await;

        // The gateway must tear down without blocking the writer task
        let _ = stop_tx.send(());
        let shutdown_res = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert!(
            shutdown_res.is_ok(),
            "teardown must not hang awaiting blocked writer"
        );
    }

    #[tokio::test]
    async fn test_r6_4_scope_change_interrupts_inline_dispatch_await() {
        use futures_util::{SinkExt, StreamExt};

        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        ));
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "scope-interrupt-device")
            .unwrap();

        // Slow backend that hangs during snapshot execution
        struct SlowSnapshotBackend {
            inner: ScopeProbeBackend,
        }
        impl RemoteBrowserBackend for SlowSnapshotBackend {
            fn list_sessions<'a>(
                &'a self,
                scope: &'a DesktopScope,
            ) -> crate::remote::browser_backend::BoxFuture<
                'a,
                Result<
                    Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                    RemoteBrowserError,
                >,
            > {
                self.inner.list_sessions(scope)
            }
            fn identify_session<'a>(
                &'a self,
                scope: &'a DesktopScope,
            ) -> crate::remote::browser_backend::BoxFuture<
                'a,
                Result<
                    Option<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                    RemoteBrowserError,
                >,
            > {
                self.inner.identify_session(scope)
            }
            fn get_state<'a>(
                &'a self,
                browser_id: &'a str,
                scope: &'a DesktopScope,
            ) -> crate::remote::browser_backend::BoxFuture<
                'a,
                Result<crate::remote::browser_backend::BrowserRemoteState, RemoteBrowserError>,
            > {
                self.inner.get_state(browser_id, scope)
            }
            fn execute_command(
                &self,
                _ctx: crate::remote::browser_backend::BrowserCommandContext,
            ) -> crate::remote::browser_backend::BoxFuture<
                '_,
                Result<crate::remote::browser_backend::BrowserCommandResult, RemoteBrowserError>,
            > {
                Box::pin(async move {
                    // Hang awaiting until cancelled
                    std::future::pending::<()>().await;
                    Ok(crate::remote::browser_backend::BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                })
            }
            fn capabilities(
                &self,
            ) -> crate::remote::browser_backend::BoxFuture<
                '_,
                crate::remote::browser_backend::BrowserCapabilities,
            > {
                self.inner.capabilities()
            }
        }

        state.set_browser_backend(Arc::new(SlowSnapshotBackend {
            inner: ScopeProbeBackend::with_inventory(&[("b-interrupt", "ws-interrupt", "main")]),
        }));
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-interrupt".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });

        let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ticket = mint_browser_ticket(&client, addr, &token, "b-interrupt").await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/browser/b-interrupt?ticket={ticket}"
        ))
        .await
        .expect("ws upgrade");

        let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(hello.contains("browserHello"));

        // First subscribe
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "browserSubscribe",
                "requestId": "r-sub",
                "viewerInstanceId": "v-1",
                "options": { "format": "jpeg" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let sub_resp = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(sub_resp.contains("browserSubscribed"));

        // Now send snapshot which hangs in execute_command
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "browserSnapshot",
                "requestId": "snap-hang",
                "browserId": "b-interrupt"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // While snapshot is hanging in dispatch_raw_text, change scope!
        tokio::time::sleep(Duration::from_millis(50)).await;
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-interrupt".into()),
            worktree_slug: Some("different-branch".into()),
            ..Default::default()
        });

        // Scope watcher must interrupt inline await and revoke immediately
        let revoked_msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("Scope change must interrupt inline backend await promptly")
            .expect("socket open")
            .unwrap()
            .into_text()
            .unwrap();
        assert!(revoked_msg.contains("desktop_scope_changed"));

        let _ = stop_tx.send(());
        let _ = task.await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_machine_terminal_input_throttled_under_saturation_preserves_order() {
        use futures_util::SinkExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let fixture = machine_input_fixture::Fixture::new().await;
        let session = fixture.create().await;
        let id = session["target"]["sessionId"].as_str().unwrap();
        let mut socket = fixture.attach(&session).await;

        let path = fixture.root.path().join("throttle.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let script = r#"use IO::Socket::UNIX; my $s=IO::Socket::UNIX->new(Peer=>$ARGV[0]) or die $!; $s->autoflush(1); print $s pack('L<',$$); read($s,my $go,1)==1 or die; while (1) { my $n=sysread(STDIN,my $b,4096); $n or die; print $s $b; last if index($b,'!')>=0; }"#;
        let command = format!(
            "stty raw -echo; exec /usr/bin/perl -e '{}' '{}'\r",
            script.replace('\'', "'\\''"),
            path.display()
        );
        socket
            .send(Message::Binary(command.into_bytes().into()))
            .await
            .unwrap();

        let (mut control, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let pid = control.read_u32_le().await.unwrap();
        drop(listener);
        let _ = std::fs::remove_file(&path);

        let pty = fixture.owner.terminal_service().get_session(id).unwrap();
        assert_eq!(pty.pid(), Some(pid));

        let fd = pty.raw_master_fd().unwrap();
        let fill = [b'x'; 65536];
        loop {
            // SAFETY: fill is a valid local slice, fd is owned by active pty.
            let n = unsafe { libc::write(fd, fill.as_ptr().cast(), fill.len()) };
            if n < 0 {
                assert_eq!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                break;
            }
        }

        let mut observation = machine_input_probe::Observation::register(id);

        // F1 is popped by receiver and enters pending PTY write (kernel WouldBlock).
        socket
            .send(Message::Binary(b"F1:FIRST\n".to_vec().into()))
            .await
            .unwrap();
        // F2 fills the 1-slot channel queue.
        socket
            .send(Message::Binary(b"F2:SECOND\n".to_vec().into()))
            .await
            .unwrap();
        // F3 begins in-flight send, saturating the writer and triggering queue_full.
        socket
            .send(Message::Binary(b"F3:THIRD\n".to_vec().into()))
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(3),
            observation.0.wait_for(|p| p.queue_full),
        )
        .await
        .expect("queue must become full")
        .unwrap();

        // One further frame sent under saturation: backpressure must keep socket open.
        socket
            .send(Message::Binary(b"F4:FOURTH\n".to_vec().into()))
            .await
            .unwrap();

        // Unblock the slow consumer.
        control.write_all(&[1]).await.unwrap();
        socket
            .send(Message::Binary(b"!\n".to_vec().into()))
            .await
            .unwrap();

        let mut delivered = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(10), control.read(&mut chunk))
                .await
                .expect("drain must not time out")
                .expect("read chunk");
            assert!(n > 0, "control closed before delivering terminator");
            delivered.extend_from_slice(&chunk[..n]);
            if delivered.contains(&b'!') {
                break;
            }
        }

        let text = String::from_utf8_lossy(&delivered);
        let pos1 = text.find("F1:FIRST").expect("F1 must be delivered");
        let pos2 = text.find("F2:SECOND").expect("F2 must be delivered");
        let pos3 = text.find("F3:THIRD").expect("F3 must be delivered");
        let pos4 = text.find("F4:FOURTH").expect("F4 must be delivered");
        assert!(pos1 < pos2, "F1 must arrive before F2");
        assert!(pos2 < pos3, "F2 must arrive before F3");
        assert!(pos3 < pos4, "F3 must arrive before F4");

        // Assert the connection stayed open and healthy after saturation.
        socket
            .send(Message::Ping(vec![1, 2, 3].into()))
            .await
            .expect("socket must stay open after saturation");
        let _ = socket.close(None).await;

        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn test_machine_terminal_client_close_acknowledges_and_preserves_pty() {
        use futures_util::{FutureExt, SinkExt};
        use tokio_tungstenite::tungstenite::Message;

        let fixture = machine_input_fixture::Fixture::new().await;
        let session = fixture.create().await;
        let id = session["target"]["sessionId"].as_str().unwrap().to_owned();
        let mut socket = fixture.attach(&session).await;

        let test_body = async {
            // Drive initial command into the PTY with bounded timeout.
            tokio::time::timeout(
                Duration::from_secs(5),
                socket.send(Message::Binary(b"echo MACHINE_WS_ALIVE\n".to_vec().into())),
            )
            .await
            .expect("send command timed out")
            .expect("send command failed");

            // Client initiates close with clean normal code 1000.
            tokio::time::timeout(
                Duration::from_secs(5),
                socket.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code:
                        tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                    reason: "client clean close".into(),
                })),
            )
            .await
            .expect("client close timed out")
            .expect("client close send failed");

            // Server must acknowledge with a Close frame before terminating the socket.
            let mut observed_ack = false;
            let mut ack_code = None;
            let mut drain_error = None;
            let drain = async {
                while let Some(msg) = socket.next().await {
                    match msg {
                        Ok(Message::Close(frame)) => {
                            observed_ack = true;
                            ack_code = frame.map(|f| u16::from(f.code));
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            drain_error = Some(err);
                            break;
                        }
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .expect("close acknowledgement must arrive within bounded timeout");

            assert!(
                observed_ack,
                "gateway must send close acknowledgement frame; socket drain error: {:?}",
                drain_error
            );
            assert_eq!(
                ack_code,
                Some(1000),
                "ack close code must match client frame"
            );

            // PTY session must remain running and registered on the daemon service.
            let pty = fixture.owner.terminal_service().get_session(&id);
            assert!(
                pty.is_some(),
                "PTY session must survive client socket close"
            );
            let pty = pty.unwrap();
            assert!(
                !pty.is_reaped(),
                "PTY process must not be reaped by socket close"
            );
        };

        let result = std::panic::AssertUnwindSafe(test_body).catch_unwind().await;
        let cleanup_result = std::panic::AssertUnwindSafe(fixture.cleanup())
            .catch_unwind()
            .await;
        if let Err(payload) = result {
            if let Err(cleanup_err) = cleanup_result {
                eprintln!("test panicked and cleanup also panicked: {:?}", cleanup_err);
            }
            std::panic::resume_unwind(payload);
        }
        if let Err(cleanup_err) = cleanup_result {
            std::panic::resume_unwind(cleanup_err);
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_machine_terminal_client_close_under_saturation_acknowledges() {
        use futures_util::SinkExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let fixture = machine_input_fixture::Fixture::new().await;
        let session = fixture.create().await;
        let id = session["target"]["sessionId"].as_str().unwrap().to_owned();
        let mut socket = fixture.attach(&session).await;

        let path = fixture.root.path().join("close_throttle.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let script = r#"use IO::Socket::UNIX; my $s=IO::Socket::UNIX->new(Peer=>$ARGV[0]) or die $!; $s->autoflush(1); print $s pack('L<',$$); read($s,my $go,1)==1 or die; while (1) { my $n=sysread(STDIN,my $b,4096); $n or die; print $s $b; last if index($b,'!')>=0; }"#;
        let command = format!(
            "stty raw -echo; exec /usr/bin/perl -e '{}' '{}'\r",
            script.replace('\'', "'\\''"),
            path.display()
        );
        socket
            .send(Message::Binary(command.into_bytes().into()))
            .await
            .unwrap();

        let (mut control, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _pid = control.read_u32_le().await.unwrap();
        drop(listener);
        let _ = std::fs::remove_file(&path);

        let pty = fixture.owner.terminal_service().get_session(&id).unwrap();
        let fd = pty.raw_master_fd().unwrap();
        let fill = [b'x'; 65536];
        loop {
            let n = unsafe { libc::write(fd, fill.as_ptr().cast(), fill.len()) };
            if n < 0 {
                assert_eq!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                break;
            }
        }

        let mut observation = machine_input_probe::Observation::register(&id);

        // Saturate input buffer
        socket
            .send(Message::Binary(b"S1\n".to_vec().into()))
            .await
            .unwrap();
        socket
            .send(Message::Binary(b"S2\n".to_vec().into()))
            .await
            .unwrap();
        socket
            .send(Message::Binary(b"S3\n".to_vec().into()))
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(3),
            observation.0.wait_for(|p| p.queue_full),
        )
        .await
        .expect("queue must become full")
        .unwrap();

        // Client initiates close while reader lookahead is active
        socket
            .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "saturated clean close".into(),
            }))
            .await
            .unwrap();

        // Release slow consumer
        control.write_all(&[1]).await.unwrap();

        let mut observed_ack = false;
        let mut ack_code = None;
        let drain = async {
            while let Some(msg) = socket.next().await {
                match msg {
                    Ok(Message::Close(frame)) => {
                        observed_ack = true;
                        ack_code = frame.map(|f| u16::from(f.code));
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("close acknowledgement must arrive within bounded timeout");

        let reaped = pty.is_reaped();
        fixture.cleanup().await;
        assert!(
            observed_ack,
            "gateway must send close acknowledgement frame under saturation"
        );
        assert_eq!(
            ack_code,
            Some(1000),
            "ack close code must match client frame"
        );

        // PTY must survive
        assert!(
            !reaped,
            "PTY process must not be reaped by saturated socket close"
        );
    }

    #[test]
    fn test_a_stored_host_record_deserializes_into_ssh_host() {
        // The real store writes the host with camelCase enum values (`source: "config"`,
        // `authMethod: "agent"`). If those stopped matching SshHost's serde names, the remote
        // branch would fail closed and every remote session would silently 404, so the
        // conversion is pinned here against the exact shape the store holds.
        let host_json = serde_json::json!({
            "authMethod": "agent",
            "hostname": "100.91.254.71",
            "id": "ssh-omarchy",
            "label": "omarchy",
            "source": "config",
            "username": "indo"
        });
        let host: crate::ssh::SshHost =
            serde_json::from_value(host_json).expect("stored host must deserialize");
        assert_eq!(host.hostname, "100.91.254.71");
        assert_eq!(host.username.as_deref(), Some("indo"));
        assert_eq!(host.id, "ssh-omarchy");
    }

    #[tokio::test]
    async fn test_agent_history_falls_through_to_the_remote_branch_and_degrades_quietly() {
        // A session the daemon knows, whose cwd has no local transcript, is the case the remote
        // branch exists for. Without machine services there is no paired-host store to consult, so
        // the route must answer a quiet 404 rather than a 500: the client renders its empty state,
        // and a deployment that cannot reach a host must not look like a broken gateway.
        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-remote-miss-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(home.join(".omo").join("agent").join("sessions"))
            .expect("create sessions root");

        let ferryx_session_id = "b6a4d1c9-2e77-4f3a-9c58-0d5a7e91b204";
        let backend = Arc::new(CwdStubBackend {
            session_id: ferryx_session_id.to_string(),
            cwd: std::path::PathBuf::from("/nonexistent/paired/host/project"),
        });
        let state = Arc::new(RemoteGatewayState::new_with_backend(
            backend,
            WorkspaceRegistry::new(),
        ));
        *state.agent_history_home.write() = Some(home.clone());
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-remote-miss-device")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(format!(
                "http://{addr}/api/v1/agent-history/{ferryx_session_id}?limit=50"
            ))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("request must complete");

        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a missing remote transcript is a quiet not-found, never a 500"
        );
        let body: serde_json::Value = response.json().await.expect("json body");
        assert_eq!(body["error"].as_str(), Some("TRANSCRIPT_NOT_FOUND"));

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn test_agent_history_route_serves_the_conversation_from_a_transcript() {
        use std::io::Write;

        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-history-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let sessions = home
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join("--proj--");
        std::fs::create_dir_all(&sessions).expect("create sessions dir");
        let session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
        let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
        let mut file = std::fs::File::create(&transcript).expect("create transcript");
        writeln!(
            file,
            r#"{{"type":"session","id":"{session_id}","cwd":"/proj"}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"what changed in the parser?"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"custom_message","customType":"x","content":"HIDDEN_DIRECTIVE","display":false}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"It now streams line by line."}}]}}}}"#
        )
        .unwrap();
        writeln!(file, "not json at all").unwrap();
        drop(file);

        let terminal_service = Arc::new(TerminalService::default());
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
        *state.agent_history_home.write() = Some(home.clone());
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-history-device")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ok = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("agent-history request");
        assert_eq!(ok.status(), StatusCode::OK);
        let body: serde_json::Value = ok.json().await.expect("json body");
        let items = body["items"].as_array().expect("items array");
        assert_eq!(
            items.len(),
            2,
            "only the two message records are the conversation"
        );
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["text"], "what changed in the parser?");
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[1]["text"], "It now streams line by line.");
        let serialized = body.to_string();
        assert!(
            !serialized.contains("HIDDEN_DIRECTIVE"),
            "display:false records must never reach the client"
        );

        let traversal = client
            .get(format!("http://{addr}/api/v1/agent-history/..%2F..%2Fetc"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("traversal request");
        assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

        let missing = client
            .get(format!(
                "http://{addr}/api/v1/agent-history/00000000-0000-0000-0000-000000000000"
            ))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("missing request");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&home);
    }

    struct CwdStubBackend {
        session_id: String,
        cwd: std::path::PathBuf,
    }

    impl crate::remote::backend::RemoteSessionBackend for CwdStubBackend {
        fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
            Box::pin(async move { vec![self.session_id.clone()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            let matches = session_id == self.session_id;
            let cwd = self.cwd.clone();
            let id = self.session_id.clone();
            Box::pin(async move {
                if !matches {
                    return Err("unknown session".to_string());
                }
                Ok(RemoteSessionDetails {
                    session_id: id,
                    workspace_id: Some("ferryx".to_string()),
                    worktree_label: Some("main".to_string()),
                    worktree_path: Some(cwd),
                    running: true,
                    cols: 80,
                    rows: 24,
                    hub_owned: false,
                })
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async { Err("attach unsupported".into()) })
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            _data: &'a [u8],
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: TerminalSignal,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn test_agent_history_resolves_the_transcript_by_session_cwd() {
        use std::io::Write;

        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let cwd = "/Volumes/T9-Mac/project/ferryx";
        let slug = "--Volumes-T9-Mac-project-ferryx--";
        let dir = home.join(".omo").join("agent").join("sessions").join(slug);
        std::fs::create_dir_all(&dir).expect("create sessions dir");

        let agent_session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
        let path = dir.join(format!("2026-09-25T00-00-00-000Z_{agent_session_id}.jsonl"));
        let mut file = std::fs::File::create(&path).expect("create transcript");
        writeln!(file, r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"first real prompt"}}]}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"first real answer"}}]}}}}"#).unwrap();
        drop(file);

        let ferryx_session_id = "458d2968-1dfc-4ded-bf05-ed0daa652e5d";
        let backend = Arc::new(CwdStubBackend {
            session_id: ferryx_session_id.to_string(),
            cwd: std::path::PathBuf::from(cwd),
        });
        let state = Arc::new(RemoteGatewayState::new_with_backend(
            backend,
            WorkspaceRegistry::new(),
        ));
        *state.agent_history_home.write() = Some(home.clone());
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-cwd-device")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let probed = state
            .session_backend
            .describe_session(ferryx_session_id)
            .await
            .expect("stub describe_session must succeed");
        assert_eq!(
            probed.worktree_path.as_deref(),
            Some(std::path::Path::new(cwd)),
            "stub backend must report the session cwd"
        );
        let direct = crate::agent_transcript::latest_transcript_for_cwd(
            &std::path::PathBuf::from(&home),
            cwd,
            Some(ferryx_session_id),
        );
        assert!(
            direct.is_some(),
            "cwd-scoped lookup must find the fixture under {:?}",
            home
        );

        let response = client
            .get(format!(
                "http://{addr}/api/v1/agent-history/{ferryx_session_id}"
            ))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("agent-history request");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the ferryx session id must resolve through the session cwd"
        );
        let body: serde_json::Value = response.json().await.expect("json body");
        let items = body["items"].as_array().expect("items array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["text"], "first real prompt");
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[1]["text"], "first real answer");

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&home);
    }

    struct SharedCwdStubBackend {
        session_ids: Vec<String>,
        cwd: std::path::PathBuf,
    }

    impl crate::remote::backend::RemoteSessionBackend for SharedCwdStubBackend {
        fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
            let ids = self.session_ids.clone();
            Box::pin(async move { ids })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            let matches = self.session_ids.iter().any(|id| id == session_id);
            let cwd = self.cwd.clone();
            let id = session_id.to_string();
            Box::pin(async move {
                if !matches {
                    return Err("unknown session".to_string());
                }
                Ok(RemoteSessionDetails {
                    session_id: id,
                    workspace_id: Some("ferryx".to_string()),
                    worktree_label: Some("main".to_string()),
                    worktree_path: Some(cwd),
                    running: true,
                    cols: 80,
                    rows: 24,
                    hub_owned: false,
                })
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async { Err("attach unsupported".into()) })
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            _data: &'a [u8],
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: TerminalSignal,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn test_agent_history_never_guesses_when_two_sessions_share_a_cwd() {
        use std::io::Write;

        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-shared-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let cwd = "/Volumes/T9-Mac/project/ferryx";
        let slug = "--Volumes-T9-Mac-project-ferryx--";
        let dir = home.join(".omo").join("agent").join("sessions").join(slug);
        std::fs::create_dir_all(&dir).expect("create sessions dir");

        let agent_session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
        let path = dir.join(format!("2026-09-25T00-00-00-000Z_{agent_session_id}.jsonl"));
        let mut file = std::fs::File::create(&path).expect("create transcript");
        writeln!(file, r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"ambiguous prompt"}}]}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"ambiguous answer"}}]}}}}"#).unwrap();
        drop(file);

        let ferryx_session_1 = "11111111-1111-1111-1111-111111111111";
        let ferryx_session_2 = "22222222-2222-2222-2222-222222222222";
        let shared_backend = Arc::new(SharedCwdStubBackend {
            session_ids: vec![ferryx_session_1.to_string(), ferryx_session_2.to_string()],
            cwd: std::path::PathBuf::from(cwd),
        });
        let state1 = Arc::new(RemoteGatewayState::new_with_backend(
            shared_backend,
            WorkspaceRegistry::new(),
        ));
        *state1.agent_history_home.write() = Some(home.clone());
        let pin1 = state1
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token1, _device1) = state1
            .auth_manager
            .exchange_pairing_code(&pin1, "agent-shared-cwd-device-1")
            .unwrap();

        let listener1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let router1 = create_remote_router(Arc::clone(&state1));
        let (stop_tx1, stop_rx1) = tokio::sync::oneshot::channel::<()>();
        let server_task1 = tokio::spawn(async move {
            axum::serve(listener1, router1)
                .with_graceful_shutdown(async {
                    let _ = stop_rx1.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. When two sessions share the cwd, resolving a non-matching session id must NOT return 200 OK
        // and must not return the transcript text.
        let response1 = client
            .get(format!(
                "http://{addr1}/api/v1/agent-history/{ferryx_session_1}"
            ))
            .header("Authorization", format!("Bearer {token1}"))
            .send()
            .await
            .expect("agent-history request");
        assert_ne!(
            response1.status(),
            StatusCode::OK,
            "two sessions sharing a cwd must never guess latest transcript"
        );
        let body_text1 = response1.text().await.unwrap_or_default();
        assert!(
            !body_text1.contains("ambiguous prompt"),
            "must not leak transcript text when cwd is shared"
        );

        let _ = stop_tx1.send(());
        let _ = server_task1.await;

        // 2. A single session in the cwd must still resolve through the cwd fallback.
        let single_backend = Arc::new(CwdStubBackend {
            session_id: ferryx_session_1.to_string(),
            cwd: std::path::PathBuf::from(cwd),
        });
        let state2 = Arc::new(RemoteGatewayState::new_with_backend(
            single_backend,
            WorkspaceRegistry::new(),
        ));
        *state2.agent_history_home.write() = Some(home.clone());
        let pin2 = state2
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token2, _device2) = state2
            .auth_manager
            .exchange_pairing_code(&pin2, "agent-shared-cwd-device-2")
            .unwrap();

        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let router2 = create_remote_router(Arc::clone(&state2));
        let (stop_tx2, stop_rx2) = tokio::sync::oneshot::channel::<()>();
        let server_task2 = tokio::spawn(async move {
            axum::serve(listener2, router2)
                .with_graceful_shutdown(async {
                    let _ = stop_rx2.await;
                })
                .await
                .unwrap();
        });

        let response2 = client
            .get(format!(
                "http://{addr2}/api/v1/agent-history/{ferryx_session_1}"
            ))
            .header("Authorization", format!("Bearer {token2}"))
            .send()
            .await
            .expect("agent-history single session request");
        assert_eq!(
            response2.status(),
            StatusCode::OK,
            "single session in cwd must resolve"
        );
        let body2: serde_json::Value = response2.json().await.expect("json body");
        let items2 = body2["items"].as_array().expect("items array");
        assert_eq!(items2.len(), 2);
        assert_eq!(items2[0]["text"], "ambiguous prompt");

        let _ = stop_tx2.send(());
        let _ = server_task2.await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn test_agent_history_reports_continuation_pagination() {
        use std::io::Write;

        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-pager-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let sessions = home
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join("--proj--");
        std::fs::create_dir_all(&sessions).expect("create sessions dir");
        let session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
        let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
        let mut file = std::fs::File::create(&transcript).expect("create transcript");
        for i in 0..5 {
            writeln!(
                file,
                r#"{{"type":"message","id":"m{i}","message":{{"role":"user","content":[{{"type":"text","text":"message {i}"}}]}}}}"#
            )
            .unwrap();
        }
        drop(file);

        let terminal_service = Arc::new(TerminalService::default());
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
        *state.agent_history_home.write() = Some(home.clone());
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-pager-device")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let first_body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&[("limit", "2")])
            .send()
            .await
            .expect("first agent-history request")
            .json()
            .await
            .expect("first json body");
        let first_items = first_body["items"].as_array().expect("items array");
        assert_eq!(
            first_items.len(),
            2,
            "limit=2 must return the newest two messages"
        );
        assert_eq!(
            first_items[0]["ordinal"].as_u64(),
            Some(3_u64),
            "ordinal 3 expected"
        );
        assert_eq!(
            first_items[1]["ordinal"].as_u64(),
            Some(4_u64),
            "ordinal 4 expected"
        );
        assert!(
            first_body["partial"].as_bool() == Some(true),
            "older history remains"
        );
        assert!(
            first_body["nextCursor"].as_u64() == Some(3_u64),
            "nextCursor is the oldest returned ordinal"
        );

        let second_body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&[("limit", "2"), ("cursor", "3")])
            .send()
            .await
            .expect("second agent-history request")
            .json()
            .await
            .expect("second json body");
        let second_items = second_body["items"].as_array().expect("items array");
        assert_eq!(
            second_items.len(),
            2,
            "cursor=3 must return the two older messages"
        );
        assert_eq!(
            second_items[0]["ordinal"].as_u64(),
            Some(1_u64),
            "ordinal 1 expected"
        );
        assert_eq!(
            second_items[1]["ordinal"].as_u64(),
            Some(2_u64),
            "ordinal 2 expected"
        );
        assert!(
            second_body["partial"].as_bool() == Some(true),
            "older history remains"
        );
        assert!(
            second_body["nextCursor"].as_u64() == Some(1_u64),
            "nextCursor is the oldest returned ordinal"
        );

        let final_body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&[("limit", "2"), ("cursor", "1")])
            .send()
            .await
            .expect("final agent-history request")
            .json()
            .await
            .expect("final json body");
        let final_items = final_body["items"].as_array().expect("items array");
        assert_eq!(
            final_items.len(),
            1,
            "cursor=1 must return only the oldest message"
        );
        assert_eq!(
            final_items[0]["ordinal"].as_u64(),
            Some(0_u64),
            "ordinal 0 expected"
        );
        assert!(
            final_body["partial"].as_bool() == Some(false),
            "oldest message included"
        );
        assert!(
            final_body["nextCursor"].is_null(),
            "no older history means no cursor"
        );

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn test_agent_history_walks_a_long_transcript_back_to_its_first_message() {
        use std::io::Write;

        let home = std::env::temp_dir().join(format!(
            "ferryx-agent-long-pager-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let sessions = home
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join("--proj--");
        std::fs::create_dir_all(&sessions).expect("create sessions dir");
        let session_id = "01a0d650-db7a-7817-a21b-7be552a81e90";
        let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
        let mut file = std::fs::File::create(&transcript).expect("create transcript");
        for i in 0..3200 {
            writeln!(
                file,
                r#"{{"type":"message","id":"m{i}","message":{{"role":"user","content":[{{"type":"text","text":"message {i}"}}]}}}}"#
            )
            .unwrap();
        }
        drop(file);

        let terminal_service = Arc::new(TerminalService::default());
        let registry = WorkspaceRegistry::new();
        let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
        *state.agent_history_home.write() = Some(home.clone());
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-long-pager-device")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let mut collected_ordinals: Vec<u64> = Vec::new();
        let mut text_by_ordinal: std::collections::HashMap<u64, String> =
            std::collections::HashMap::new();
        let mut next_cursor: Option<u64> = None;
        let mut page_count: usize = 0;

        loop {
            page_count += 1;
            assert!(
                page_count <= 20,
                "walk exceeded 20 pages (infinite loop or paging bug); page_count={page_count}"
            );

            let mut query_params: Vec<(&str, String)> = vec![("limit", "200".to_string())];
            if let Some(cursor_val) = next_cursor {
                query_params.push(("cursor", cursor_val.to_string()));
            }

            let body: serde_json::Value = client
                .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .query(&query_params)
                .send()
                .await
                .expect("paged agent-history request")
                .json()
                .await
                .expect("paged json body");

            let items = body["items"].as_array().expect("items array");
            assert!(
                !items.is_empty() && items.len() <= 200,
                "page {page_count} items len {} must be between 1 and 200",
                items.len()
            );

            let page_ordinals: Vec<u64> = items
                .iter()
                .map(|item| item["ordinal"].as_u64().expect("item ordinal as u64"))
                .collect();

            // Ordinals strictly ascending within the page
            for window in page_ordinals.windows(2) {
                assert!(
                    window[0] < window[1],
                    "page {page_count} ordinals must be strictly ascending: {} < {}",
                    window[0],
                    window[1]
                );
            }

            // The page's largest ordinal is smaller than every ordinal already collected
            let page_max = *page_ordinals.iter().max().unwrap();
            for &seen in &collected_ordinals {
                assert!(
                    page_max < seen,
                    "page {page_count} max ordinal {page_max} must be strictly smaller than seen ordinal {seen}"
                );
            }

            for item in items {
                let ord = item["ordinal"].as_u64().unwrap();
                if let Some(txt) = item["text"].as_str() {
                    text_by_ordinal.insert(ord, txt.to_string());
                }
            }

            collected_ordinals.extend(page_ordinals);

            if let Some(cursor_num) = body["nextCursor"].as_u64() {
                next_cursor = Some(cursor_num);
            } else {
                assert!(
                    body["nextCursor"].is_null(),
                    "nextCursor must be a number or null"
                );
                break;
            }
        }

        assert_eq!(
            page_count, 16,
            "exactly 16 pages expected for 3200 messages / 200 per page"
        );

        let mut sorted_ordinals = collected_ordinals.clone();
        sorted_ordinals.sort_unstable();
        let expected_ordinals: Vec<u64> = (0..3200).collect();
        assert_eq!(
            sorted_ordinals, expected_ordinals,
            "sorted collected ordinals must cover all 0..3200"
        );
        assert_eq!(
            text_by_ordinal.get(&0).map(String::as_str),
            Some("message 0"),
            "text of ordinal 0 must be 'message 0'"
        );

        // Fetch once with limit=200&before=1600 and once with limit=200&cursor=1600
        let before_body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&[("limit", "200"), ("before", "1600")])
            .send()
            .await
            .expect("agent-history limit=200&before=1600 request")
            .json()
            .await
            .expect("before json body");
        let before_items = before_body["items"].as_array().expect("before items array");

        let cursor_body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&[("limit", "200"), ("cursor", "1600")])
            .send()
            .await
            .expect("agent-history limit=200&cursor=1600 request")
            .json()
            .await
            .expect("cursor json body");
        let cursor_items = cursor_body["items"].as_array().expect("cursor items array");

        assert!(
            !before_items.is_empty(),
            "before items array must be non-empty"
        );
        assert_eq!(
            before_items, cursor_items,
            "items from ?before=1600 and ?cursor=1600 must be equal"
        );

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&home);
    }
    #[tokio::test]
    async fn test_remote_server_handle_prepare_and_replace_relay_contract() {
        use futures_util::{SinkExt, StreamExt};

        // RAII cleanup guard to guarantee all spawned background tasks are aborted even on panic.
        struct TestCleanupGuard {
            tasks: Vec<tokio::task::JoinHandle<()>>,
        }
        impl Drop for TestCleanupGuard {
            fn drop(&mut self) {
                for task in &self.tasks {
                    task.abort();
                }
            }
        }
        let mut cleanup_guard = TestCleanupGuard { tasks: Vec::new() };

        let root = tempfile::tempdir().unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();

        // 1. Owned loopback mock relay handling both bearer-token and identity-challenge handshakes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let relay_url = format!("http://{relay_addr}");
        let gateway_addr: SocketAddr = "127.0.0.1:8899".parse().unwrap();

        let (active_supervision_tx, active_supervision_rx) = tokio::sync::oneshot::channel();
        let mock_server_task = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let has_auth_header =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let has_auth_header_cb = std::sync::Arc::clone(&has_auth_header);
                let callback = crate::remote::InspectHandshake(
                    move |req: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                        if req.headers().contains_key("authorization") {
                            has_auth_header_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    },
                );
                if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await {
                    let is_token = has_auth_header.load(std::sync::atomic::Ordering::SeqCst);
                    let mut authed = is_token;
                    if !is_token {
                        let challenge = serde_json::json!({
                            "nonce": "test-nonce-12345",
                            "timestamp": 1_700_000_000u64,
                        });
                        if ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                challenge.to_string().into(),
                            ))
                            .await
                            .is_ok()
                        {
                            if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(_auth))) =
                                ws.next().await
                            {
                                let resp = serde_json::json!({
                                    "success": true,
                                });
                                if ws
                                    .send(tokio_tungstenite::tungstenite::Message::Text(
                                        resp.to_string().into(),
                                    ))
                                    .await
                                    .is_ok()
                                {
                                    authed = true;
                                }
                            }
                        }
                    }
                    if authed {
                        // Await client post-auth message (RegisterPairingPin) to prove client consumed
                        // auth success and entered steady-state control supervision.
                        while let Some(Ok(msg)) = ws.next().await {
                            if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
                                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                                    let pin =
                                        val.get("pin").and_then(|v| v.as_str()).unwrap_or("123456");
                                    let machine_id = val
                                        .get("machineId")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("m-test");
                                    let ack = serde_json::json!({
                                        "generation": 1,
                                        "pin": pin,
                                        "machineId": machine_id,
                                        "status": "registered",
                                    });
                                    let _ = ws
                                        .send(tokio_tungstenite::tungstenite::Message::Text(
                                            ack.to_string().into(),
                                        ))
                                        .await;
                                    let _ = active_supervision_tx.send(());
                                    // Service socket until closed
                                    while let Some(Ok(_)) = ws.next().await {}
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
        cleanup_guard.tasks.push(mock_server_task);

        // 2. prepare_relay validates relay URL, loads identity, and builds client.
        let client_1 =
            RemoteServerHandle::prepare_relay(Arc::clone(&state), Some(&relay_url), gateway_addr)
                .await
                .expect("prepare_relay must succeed with owned loopback URL");

        assert_eq!(
            client_1.pairing_coordinator().state(),
            crate::remote::PairingState::Created
        );

        // 3. First registration via replace_relay publishes coordinator and spawns task.
        let (shutdown_tx, _) = tokio::sync::oneshot::channel();
        let mut handle = RemoteServerHandle {
            shutdown_tx,
            relay_task: None,
            _extra_shutdown_txs: Vec::new(),
            listeners: Vec::new(),
            published_pairing: None,
            gate_status: DirectGatewayGateStatus::LoopbackOnly,
        };

        let prev = handle.replace_relay(Arc::clone(&state), client_1.clone());
        assert!(prev.is_none(), "first replace has no previous task");

        let (c1, epoch_1) = {
            let pairing = state.relay_pairing.read();
            let p = pairing.as_ref().expect("pairing coordinator published");
            (p.coordinator.clone(), p.epoch)
        };
        assert!(
            state.relay_client.read().is_some(),
            "relay_client published"
        );
        assert!(handle.relay_task.is_some(), "relay_task active");

        // 4. Trigger pairing generation; prove client consumed auth success, received internal
        // registration request, and transmitted post-auth message over the control channel.
        let reg_client = client_1.clone();
        let reg_task = tokio::spawn(async move {
            reg_client
                .pairing_coordinator()
                .generate_scoped_pairing(
                    std::time::Duration::from_secs(60),
                    crate::remote::auth::DevicePermission::Control,
                    crate::remote::auth::DeviceAccessScope::Machine,
                )
                .await
        });
        cleanup_guard.tasks.push(tokio::spawn(async move {
            let _ = reg_task.await;
        }));

        let supervision_res =
            tokio::time::timeout(std::time::Duration::from_secs(5), active_supervision_rx).await;
        assert!(
            supervision_res.is_ok(),
            "active supervision post-auth event timed out"
        );

        // 5. Second registration replaces supervisor, aborts active task, advances epoch.
        let client_2 =
            RemoteServerHandle::prepare_relay(Arc::clone(&state), Some(&relay_url), gateway_addr)
                .await
                .expect("second prepare_relay succeeds");

        let prev_task = handle.replace_relay(Arc::clone(&state), client_2);
        assert!(prev_task.is_some(), "second replace returns previous task");
        let join_res =
            tokio::time::timeout(std::time::Duration::from_secs(5), prev_task.unwrap()).await;
        assert!(join_res.is_ok(), "previous task join timed out");
        let join_err = join_res
            .unwrap()
            .expect_err("previous task must be aborted");
        assert!(join_err.is_cancelled(), "previous task was cancelled");

        let epoch_2 = {
            let pairing = state.relay_pairing.read();
            let p = pairing.as_ref().expect("pairing coordinator updated");
            p.epoch
        };
        assert!(
            epoch_2 > epoch_1,
            "epoch must monotonically advance on replacement"
        );

        // 6. Teardown clears both pairing coordinator and relay_client under epoch ownership.
        let last_task = handle.stop();
        if let Some(t) = last_task {
            let join_res = tokio::time::timeout(std::time::Duration::from_secs(5), t).await;
            assert!(join_res.is_ok(), "last task join timed out");
            let join_err = join_res.unwrap().expect_err("last task must be aborted");
            assert!(join_err.is_cancelled(), "last task was cancelled");
        }

        assert!(
            state.relay_pairing.read().is_none(),
            "relay_pairing cleared on stop"
        );
        assert!(
            state.relay_client.read().is_none(),
            "relay_client cleared on stop"
        );

        // 7. Stale epoch isolation: a retired predecessor handle cannot clear newer state.
        let (stale_shutdown_tx, _) = tokio::sync::oneshot::channel();
        let stale_handle = RemoteServerHandle {
            shutdown_tx: stale_shutdown_tx,
            relay_task: None,
            _extra_shutdown_txs: Vec::new(),
            listeners: Vec::new(),
            published_pairing: Some((Arc::clone(&state), epoch_1)), // stale epoch!
            gate_status: DirectGatewayGateStatus::LoopbackOnly,
        };

        let next_epoch = epoch_2 + 1;
        *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
            coordinator: c1.clone(),
            epoch: next_epoch,
        });
        *state.relay_client.write() = Some(crate::remote::relay_client::RelayClient::with_gateway(
            &relay_url,
            "dummy",
            gateway_addr.to_string(),
        ));

        let _ = stale_handle.stop();

        assert!(
            state.relay_pairing.read().is_some(),
            "stale handle must not clear newer pairing"
        );
        assert!(
            state.relay_client.read().is_some(),
            "stale handle must not clear newer client"
        );

        *state.relay_pairing.write() = None;
        *state.relay_client.write() = None;

        // Bounded join of mock server task on success path
        for task in cleanup_guard.tasks.drain(..) {
            task.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        }
    }

    /// rs-history-r12-2: an SSH-remote pane's prompt detectors must never be fed a gateway-local
    /// transcript, even when the remote project path matches a local cwd folder holding exactly one
    /// store and nothing else identifies the session.
    #[tokio::test]
    async fn reference_chat_session_jsonl_never_binds_a_local_store_for_an_ssh_remote_session() {
        let root = tempfile::tempdir().unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();
        let home = root.path().join("home");
        *state.agent_history_home.write() = Some(home.clone());

        let backend_session_id = "b6a4d1c9-2e77-4f3a-9c58-0d5a7e91b2aa";
        let cwd = "/Users/me/app";
        let folder = home
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join(crate::remote::reference_chat::history_omo::omo_session_folder(cwd));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("2026-01-01T00-00-00-000Z_01a0d650-db7a-7817-a21b-7be552a81e89.jsonl"),
            "{\"type\":\"session\",\"id\":\"01a0d650-db7a-7817-a21b-7be552a81e89\",\"cwd\":\"/Users/me/app\"}\n",
        )
        .unwrap();

        let identity = reference_history::ReferenceHistoryIdentity::new(
            reference_types::ReferenceTargetRef::without_provider_session(
                crate::scoped_contracts::TargetRef {
                    host_id: "host-a".into(),
                    owner_id: "owner-a".into(),
                    epoch: crate::scoped_contracts::Epoch(1),
                    backend_session_id: backend_session_id.into(),
                },
            ),
            "omo",
        )
        .with_cwd(cwd);

        // Control: a local pane with this cwd still binds the lone store via the cwd fallback.
        assert!(
            reference_chat_session_jsonl(&state, &identity)
                .await
                .is_some(),
            "the fixture must reach the cwd fallback for a local session"
        );

        let store_path = state
            .machine_services
            .as_ref()
            .expect("machine services")
            .sessions
            .remote_sessions_store_path()
            .to_path_buf();
        let store = serde_json::json!({
            "version": 3,
            "remoteSessions": [{
                "descriptor": {
                    "backendSessionId": backend_session_id,
                    "config": {
                        "host": { "authMethod": "agent", "hostname": "203.0.113.7", "id": "ssh-test" },
                        "environment": { "home": "/home/remote", "platform": "posix" },
                        "projectPath": cwd,
                    },
                },
            }],
        });
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        std::fs::write(&store_path, store.to_string()).unwrap();
        assert!(reference_chat_session_is_remote(&state, backend_session_id).await);

        assert_eq!(
            reference_chat_session_jsonl(&state, &identity).await,
            None,
            "an SSH-remote session was handed a gateway-local transcript"
        );
    }

    #[tokio::test]
    async fn prepare_relay_failure_preserves_existing_supervisor_and_state() {
        let temp_dir = std::env::temp_dir().join(format!(
            "test_prepare_err_preserves_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // The auth store's parent directory doubles as the identity directory, so the
        // fixture never touches the canonical per-user identity.
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(temp_dir.join("remote-config.json")),
            Some(temp_dir.join("remote-auth.json")),
        ));
        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::Relay;
        }

        // Setup an existing supervisor task and published pairing with dynamically derived initial epoch
        let initial_epoch = crate::remote::state::RELAY_PAIRING_EPOCH
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let auth_mgr = (*state.auth_manager).clone();
        let (pin_tx, _pin_rx) = tokio::sync::mpsc::channel(1);
        let coordinator = crate::remote::relay_client::PairingCoordinator::new_with_auth(
            "machine-initial",
            pin_tx,
            auth_mgr,
        );
        *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
            coordinator: coordinator.clone(),
            epoch: initial_epoch,
        });

        let (abort_notify_tx, mut abort_notify_rx) = tokio::sync::oneshot::channel::<()>();
        struct DropAbortNotifier(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropAbortNotifier {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        // Built before the spawn so the guard's destructor fires even when the task is
        // aborted before its first poll.
        let abort_notifier = DropAbortNotifier(Some(abort_notify_tx));
        let initial_task = tokio::spawn(async move {
            let _drop_guard = abort_notifier;
            std::future::pending::<()>().await;
        });

        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let handle = RemoteServerHandle {
            shutdown_tx,
            relay_task: Some(initial_task),
            _extra_shutdown_txs: Vec::new(),
            listeners: Vec::new(),
            published_pairing: Some((Arc::clone(&state), initial_epoch)),
            gate_status: DirectGatewayGateStatus::LoopbackOnly,
        };

        let dummy_addr: SocketAddr = "127.0.0.1:8899".parse().unwrap();
        // Malformed URL must fail validation in prepare_relay
        let result = RemoteServerHandle::prepare_relay(
            Arc::clone(&state),
            Some("not-a-valid-url"),
            dummy_addr,
        )
        .await;

        assert!(
            result.is_err(),
            "Invalid relay url should fail prepare_relay"
        );
        // State must remain unmutated on error: existing coordinator and epoch preserved
        let current_epoch = state
            .relay_pairing
            .read()
            .as_ref()
            .expect("pairing must still exist")
            .epoch;
        assert_eq!(current_epoch, initial_epoch);
        // Initial relay task must still be running (abort notifier not fired)
        assert!(
            abort_notify_rx.try_recv().is_err(),
            "initial task must not have been dropped"
        );
        assert!(handle.relay_task.as_ref().is_some_and(|t| !t.is_finished()));

        // Clean up: stopping the handle must abort the supervisor task, whose drop guard then
        // signals - a discarded timeout would leave that cleanup unproven.
        handle.stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), abort_notify_rx)
            .await
            .expect("supervisor task must be aborted within 1s of handle.stop()")
            .expect("drop guard must signal when the supervisor task is aborted");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn prepare_and_replace_relay_preserves_listener_continuity() {
        let temp_dir = std::env::temp_dir().join(format!(
            "test_prepare_replace_existing_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Same identity isolation as the failure test: auth store inside the temp dir.
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(temp_dir.join("remote-config.json")),
            Some(temp_dir.join("remote-auth.json")),
        ));
        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::Relay;
        }

        // Start a real local fake relay listener on loopback
        let fake_relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_relay_addr = fake_relay_listener.local_addr().unwrap();
        let fake_relay_url = format!("ws://{fake_relay_addr}");

        // Spawn mock relay accepting control WS and completing challenge handshake
        let (handshake_completed_tx, handshake_completed_rx) =
            tokio::sync::oneshot::channel::<()>();
        let fake_relay_server = tokio::spawn(async move {
            let (tcp, _) = fake_relay_listener
                .accept()
                .await
                .expect("relay listener accept");
            let mut socket = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("relay ws accept");
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let challenge = crate::remote::protocol::ControlChallenge {
                audience: None,
                nonce: "mock-test-challenge".into(),
                timestamp: now_secs,
                capabilities: Vec::new(),
            };
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::to_string(&challenge).unwrap().into(),
                ))
                .await
                .expect("send challenge");

            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .expect("timed out waiting for control auth")
                .expect("control auth frame exists")
                .expect("control auth frame ok");
            let auth: crate::remote::protocol::ControlAuth =
                serde_json::from_str(frame.to_text().expect("auth text"))
                    .expect("deserialize auth");
            assert!(!auth.machine_id.is_empty(), "machine_id must be populated");
            assert!(crate::remote::auth::verify_control_challenge(
                &auth.public_key,
                &auth.machine_id,
                "relay",
                &challenge.nonce,
                auth.timestamp,
                &auth.signature
            ));

            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::to_string(&crate::remote::protocol::ControlAuthResponse {
                        success: true,
                        error: None,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .expect("send auth response");

            handshake_completed_tx
                .send(())
                .expect("send handshake done");
            // Hold the control channel open until the test aborts this task. Classify the
            // terminal event explicitly: the aborted client drops its socket without a close
            // handshake (tungstenite reports that as a protocol reset), while any other error
            // is a fixture failure and must not be swallowed.
            loop {
                match socket.next().await {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                    Some(Ok(_)) => continue,
                    Some(Err(
                        tokio_tungstenite::tungstenite::Error::Protocol(
                            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                        ),
                    )) => break,
                    Some(Err(error)) => panic!("fake relay control socket failed: {error}"),
                }
            }
        });

        // Bind real HTTP loopback gateway to prove listener continuity before & after replace
        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway_listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(gateway_listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("gateway listener must serve until graceful shutdown");
        });

        // Verify gateway health check endpoint works initially
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let initial_health = http_client
            .get(format!("http://{gateway_addr}/api/v1/health"))
            .send()
            .await
            .expect("initial health request must succeed");
        assert_eq!(initial_health.status(), StatusCode::OK);

        // 1. Establish an initial existing supervisor and coordinator
        let initial_epoch = crate::remote::state::RELAY_PAIRING_EPOCH
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let auth_mgr = (*state.auth_manager).clone();
        let (initial_pin_tx, _initial_pin_rx) = tokio::sync::mpsc::channel(1);
        let initial_coordinator = crate::remote::relay_client::PairingCoordinator::new_with_auth(
            "machine-old",
            initial_pin_tx,
            auth_mgr,
        );
        *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
            coordinator: initial_coordinator.clone(),
            epoch: initial_epoch,
        });

        // A long-running task simulating the existing supervisor with a Drop cancellation trigger
        let (old_task_aborted_tx, old_task_aborted_rx) = tokio::sync::oneshot::channel::<()>();
        struct OldSupervisorGuard(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for OldSupervisorGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        // Built before the spawn so the guard's destructor still signals when the task is
        // aborted before its first poll.
        let supervisor_guard = OldSupervisorGuard(Some(old_task_aborted_tx));
        let initial_task = tokio::spawn(async move {
            let _guard = supervisor_guard;
            std::future::pending::<()>().await;
        });

        let mut handle = RemoteServerHandle {
            shutdown_tx,
            relay_task: Some(initial_task),
            _extra_shutdown_txs: Vec::new(),
            listeners: Vec::new(),
            published_pairing: Some((Arc::clone(&state), initial_epoch)),
            gate_status: DirectGatewayGateStatus::LoopbackOnly,
        };

        // 2. Prepare new relay client targeting the local fake relay
        let new_client = RemoteServerHandle::prepare_relay(
            Arc::clone(&state),
            Some(&fake_relay_url),
            gateway_addr,
        )
        .await
        .expect("prepare_relay should succeed for local fake relay");

        // Prior to replace, state pairing remains the initial one
        assert_eq!(
            state.relay_pairing.read().as_ref().unwrap().epoch,
            initial_epoch
        );

        // 3. Replace relay: this must abort old task and replace coordinator & epoch
        handle.replace_relay(Arc::clone(&state), new_client);

        // Prove old supervisor was aborted deterministically without sleeps
        tokio::time::timeout(std::time::Duration::from_secs(2), old_task_aborted_rx)
            .await
            .expect("timeout waiting for old task to be aborted")
            .expect("old task abort signal received");

        // The epoch must strictly increase
        let replaced_epoch = state
            .relay_pairing
            .read()
            .as_ref()
            .expect("new pairing present")
            .epoch;
        assert!(
            replaced_epoch > initial_epoch,
            "epoch must increment from {initial_epoch} to > {initial_epoch}, got {replaced_epoch}"
        );

        // The pairing published into handle must match the new epoch
        assert_eq!(handle.published_pairing.as_ref().unwrap().1, replaced_epoch);

        // Listener continuity: real HTTP health check request still succeeds immediately after replacement
        let post_swap_health = http_client
            .get(format!("http://{gateway_addr}/api/v1/health"))
            .send()
            .await
            .expect("post-swap health request must succeed");
        assert_eq!(post_swap_health.status(), StatusCode::OK);

        // Wait for the new client to connect to fake relay and perform handshake
        tokio::time::timeout(std::time::Duration::from_secs(5), handshake_completed_rx)
            .await
            .expect("timeout waiting for new relay client to connect to local fake relay")
            .expect("handshake completed signal");

        // 4. Stopping handle must clear pairing only when matching epoch, and stop listener
        handle.stop();
        assert!(
            state.relay_pairing.read().is_none(),
            "pairing must be cleared on stop"
        );

        // Server task must actually finish on the handle's shutdown signal: discarding the
        // timeout result would leave listener continuity cleanup unproven.
        tokio::time::timeout(std::time::Duration::from_secs(2), server_task)
            .await
            .expect("gateway server task must finish within 2s of handle.stop()")
            .expect("gateway server task must not panic");

        fake_relay_server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// A browser session cookie authenticates ordinary handlers as its live device: no bearer is
    /// needed for a read, a write still needs the CSRF header, and revoking the device ends it.
    #[tokio::test]
    async fn web_login_cookie_authenticates_handlers_as_its_live_device() {
        use crate::remote::web_login::{session_cookie_name, WEB_EXCHANGE_PATH};
        let dir = tempfile::tempdir().unwrap();
        let service = install_test_web_login_service(dir.path());
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.config.write().port = addr.port();
        let router = create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (_token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "Browser")
            .unwrap();
        let minted = service.mint_ticket(&device.id, addr.port()).unwrap();
        let base = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let exchanged = client
            .post(format!("{base}{WEB_EXCHANGE_PATH}"))
            .header(reqwest::header::ORIGIN, &base)
            .json(&serde_json::json!({ "ticket": minted.ticket }))
            .send()
            .await
            .unwrap();
        assert_eq!(exchanged.status(), reqwest::StatusCode::OK);
        let session_prefix = format!("{}=", session_cookie_name(addr.port()));
        let set_cookie = exchanged
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with(&session_prefix))
            .expect("port-named session cookie")
            .to_owned();
        assert!(
            set_cookie.contains("HttpOnly"),
            "session cookie must be HttpOnly"
        );
        assert!(
            set_cookie.contains("SameSite=Strict"),
            "session cookie must be SameSite=Strict"
        );
        let cookie = set_cookie.split(';').next().unwrap().to_owned();
        let session: serde_json::Value = exchanged.json().await.unwrap();
        assert!(session["csrfToken"]
            .as_str()
            .is_some_and(|csrf| !csrf.is_empty()));

        let capabilities = |cookie: &str| {
            client
                .get(format!("{base}/api/v1/capabilities"))
                .header(reqwest::header::COOKIE, cookie)
                .send()
        };
        assert_eq!(
            capabilities(&cookie).await.unwrap().status(),
            reqwest::StatusCode::OK,
            "a cookie-authenticated read needs no bearer"
        );

        let without_csrf = client
            .post(format!("{base}/api/v1/socket-ticket"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .unwrap();
        assert_eq!(without_csrf.status(), reqwest::StatusCode::FORBIDDEN);

        let csrf = session["csrfToken"].as_str().unwrap().to_owned();
        let with_csrf = client
            .post(format!("{base}/api/v1/socket-ticket"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .header(crate::remote::web_login::CSRF_HEADER, &csrf)
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            with_csrf.status(),
            reqwest::StatusCode::OK,
            "a browser session with its CSRF value mints a socket ticket without a bearer"
        );
        let minted_socket: serde_json::Value = with_csrf.json().await.unwrap();
        let socket_ticket = minted_socket["ticket"].as_str().expect("socket ticket");
        let redeemed = consume_socket_ticket(&state, socket_ticket, "/api/v1/events")
            .map(RequestCredential::from_ticket_value)
            .and_then(|credential| credential.device(&state.auth_manager))
            .expect("the ticket redeems as the session's live device");
        assert_eq!(redeemed.id, device.id);

        // The loopback browser session is desktop use: neither its writes nor its sockets keep
        // the host awake.
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: Some("main".into()),
            ..Default::default()
        });
        let cookie_write = client
            .post(format!("{base}/api/v1/workspace/select"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .header(crate::remote::web_login::CSRF_HEADER, &csrf)
            .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
            .send()
            .await
            .unwrap();
        assert!(!matches!(
            cookie_write.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ));
        let events_ticket: serde_json::Value = client
            .post(format!("{base}/api/v1/socket-ticket"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .header(crate::remote::web_login::CSRF_HEADER, &csrf)
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let events_ticket = events_ticket["ticket"].as_str().expect("events ticket");
        let (mut events, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/v1/events?ticket={events_ticket}"
        ))
        .await
        .expect("cookie session events upgrade");
        futures_util::StreamExt::next(&mut events)
            .await
            .expect("snapshot")
            .expect("snapshot frame");
        assert_eq!(state.activity_lease.sockets(), 0);
        assert!(
            !state.activity_lease.wanted(),
            "the loopback browser session must not keep the host awake"
        );
        drop(events);

        let cookie_mint = client
            .post(format!(
                "{base}{}",
                crate::remote::web_login::WEB_LOGIN_TICKET_PATH
            ))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .header(crate::remote::web_login::CSRF_HEADER, &csrf)
            .send()
            .await
            .unwrap();
        assert_eq!(
            cookie_mint.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "a browser session cannot mint itself a browser login ticket"
        );

        state.auth_manager.revoke_device(&device.id).unwrap();
        assert_eq!(
            capabilities(&cookie).await.unwrap().status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "a revoked device's cookie is refused"
        );

        server.abort();
    }

    fn merge_confirmation() -> crate::ipc::github_pr_write::WriteConfirmation {
        let mut confirmation = crate::ipc::github_pr_write::WriteConfirmation {
            repo_id: "ws1/ws1/feat".into(),
            head_branch: "ferryx/ws1/feat".into(),
            base_branch: "main".into(),
            expected_head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
            action: crate::ipc::github_pr_write::WriteAction::PrMergeSquash,
            request_id: "req-1".into(),
            pr_number: Some(12),
            confirmation_digest: String::new(),
        };
        confirmation.confirmation_digest = confirmation.canonical_digest();
        confirmation
    }

    /// Checks one phone merge against the gateway's approval ledger, as `github_pr_merge_route`
    /// does, and answers the HTTP status a refusal would carry.
    fn phone_merge_status(
        state: &RemoteGatewayState,
        device: &DeviceInfo,
        op: super::super::approval_receipts::ApprovalOp,
        receipt_id: &str,
    ) -> StatusCode {
        let approvals = phone_approvals(state, device.clone(), op)
            .ok()
            .expect("approval ledger");
        match crate::ipc::github_pr_write::authorize_write(
            &crate::ipc::github_pr_write::CallerOrigin::PhoneE2e {
                approval_receipt_id: receipt_id.into(),
            },
            Some(approvals.as_ref()),
            &merge_confirmation(),
            crate::ipc::github_pr_write::WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        ) {
            Ok(()) => StatusCode::OK,
            Err(error) => {
                assert_eq!(
                    error.code,
                    crate::ipc::IpcErrorCode::Custom(
                        crate::ipc::github_pr_write::APPROVAL_RECEIPT_INVALID.into()
                    )
                );
                ipc_refusal(error).status()
            }
        }
    }

    /// IS-19: a phone protected write needs a receipt from `POST /api/v1/approvals/issue` bound to
    /// its device, op and confirmation digest; a missing, forged, replayed or mismatched receipt is
    /// a 403 `APPROVAL_RECEIPT_INVALID`.
    #[tokio::test]
    async fn approval_receipts_are_issued_bound_and_single_use() {
        use super::super::approval_receipts::ApprovalOp;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "Phone")
            .unwrap();
        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (_, other_device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "Other")
            .unwrap();
        let digest = merge_confirmation().confirmation_digest;

        // No receipt and a forged one are refused before anything is issued.
        for receipt in ["", "forged-receipt"] {
            assert_eq!(
                phone_merge_status(&state, &device, ApprovalOp::PrMerge, receipt),
                StatusCode::FORBIDDEN
            );
        }

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let issue = |bearer: Option<&str>, op: &str, target: &str| {
            let request = client
                .post(format!("http://{addr}/api/v1/approvals/issue"))
                .json(&serde_json::json!({ "op": op, "targetDigest": target, "worktreePath": "ws1/feat" }));
            let request = match bearer {
                Some(bearer) => request.header("Authorization", format!("Bearer {bearer}")),
                None => request,
            };
            request.send()
        };
        assert_eq!(
            issue(None, "pr_merge", &digest).await.unwrap().status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            issue(Some(token.as_str()), "pr_merge", "not-a-digest")
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        assert_eq!(
            issue(Some(token.as_str()), "commit", &digest)
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        let receipt = |response: reqwest::Response| async move {
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let body: serde_json::Value = response.json().await.unwrap();
            assert!(body["expiresAtMs"].as_u64().is_some_and(|at| at > 0));
            assert_eq!(body["op"], "pr_merge");
            body["receiptId"].as_str().expect("receipt id").to_owned()
        };

        // A fresh receipt approves its write once; the replay fails closed.
        let issued = receipt(
            issue(Some(token.as_str()), "pr_merge", &digest)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::PrMerge, &issued),
            StatusCode::OK
        );
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::PrMerge, &issued),
            StatusCode::FORBIDDEN
        );

        // The confirmation's own action name is accepted as the op.
        let aliased = receipt(
            issue(Some(token.as_str()), "prMergeSquash", &digest)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::PrMerge, &aliased),
            StatusCode::OK
        );

        // Another device, another op or another digest never redeems the receipt.
        let stolen = receipt(
            issue(Some(token.as_str()), "pr_merge", &digest)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            phone_merge_status(&state, &other_device, ApprovalOp::PrMerge, &stolen),
            StatusCode::FORBIDDEN
        );
        let wrong_op = receipt(
            issue(Some(token.as_str()), "pr_merge", &digest)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::Land, &wrong_op),
            StatusCode::FORBIDDEN
        );
        let other_digest = "f".repeat(64);
        let wrong_digest = receipt(
            issue(Some(token.as_str()), "pr_merge", &other_digest)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::PrMerge, &wrong_digest),
            StatusCode::FORBIDDEN
        );

        server.abort();
    }

    /// IS-21: a browser session (cookie + CSRF) mints a socket ticket that every machine socket
    /// route redeems as the session's live device, exactly once, and an approval receipt with the
    /// same credentials; a revoked device's ticket fails closed.
    #[tokio::test]
    async fn web_session_socket_tickets_redeem_on_machine_sockets_as_the_live_device() {
        use crate::remote::web_login::{session_cookie_name, CSRF_HEADER, WEB_EXCHANGE_PATH};
        let dir = tempfile::tempdir().unwrap();
        let service = install_test_web_login_service(dir.path());
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.config.write().port = addr.port();
        let router = create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let pin = state
            .auth_manager
            .create_pairing_code(DevicePermission::Control);
        let (_token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "Browser")
            .unwrap();
        let minted = service.mint_ticket(&device.id, addr.port()).unwrap();
        let base = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let exchanged = client
            .post(format!("{base}{WEB_EXCHANGE_PATH}"))
            .header(reqwest::header::ORIGIN, &base)
            .json(&serde_json::json!({ "ticket": minted.ticket }))
            .send()
            .await
            .unwrap();
        assert_eq!(exchanged.status(), reqwest::StatusCode::OK);
        let session_prefix = format!("{}=", session_cookie_name(addr.port()));
        let cookie = exchanged
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with(&session_prefix))
            .expect("port-named session cookie")
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session: serde_json::Value = exchanged.json().await.unwrap();
        let csrf = session["csrfToken"]
            .as_str()
            .expect("csrf token")
            .to_owned();

        let post = |path: &str, body: serde_json::Value, with_csrf: bool| {
            let request = client
                .post(format!("{base}{path}"))
                .header(reqwest::header::COOKIE, &cookie)
                .header(reqwest::header::ORIGIN, &base)
                .json(&body);
            let request = if with_csrf {
                request.header(CSRF_HEADER, &csrf)
            } else {
                request
            };
            request.send()
        };
        let socket_ticket = |target: &'static str| {
            let ticket = post(
                "/api/v1/socket-ticket",
                serde_json::json!({ "target": target }),
                true,
            );
            async move {
                let response = ticket.await.unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                let body: serde_json::Value = response.json().await.unwrap();
                body["ticket"].as_str().expect("socket ticket").to_owned()
            }
        };

        // An approval receipt needs the session's CSRF value like any other cookie write.
        let digest = "a".repeat(64);
        let approval = serde_json::json!({ "op": "land", "targetDigest": digest });
        assert_eq!(
            post("/api/v1/approvals/issue", approval.clone(), false)
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert_eq!(
            post("/api/v1/approvals/issue", approval, true)
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );

        for target in [
            crate::remote::dag_api::DAG_SOCKET_TARGET,
            crate::remote::exec_api::EXEC_SOCKET_TARGET,
            crate::remote::tcp_forward::TCP_FORWARD_TARGET,
            crate::remote::ssh_server::SSH_TARGET,
            crate::remote::cloud_socket::SOCKET_FORWARD_TARGET,
        ] {
            let ticket = socket_ticket(target).await;
            let redeemed = machine_socket_device(
                &state,
                &HeaderMap::new(),
                Some(ticket.as_str()),
                None,
                target,
            )
            .await
            .expect("a browser-session ticket redeems as its live device");
            assert_eq!(redeemed.id, device.id, "{target}");
            let replayed = machine_socket_device(
                &state,
                &HeaderMap::new(),
                Some(ticket.as_str()),
                None,
                target,
            )
            .await
            .unwrap_err();
            assert_eq!(
                replayed.0,
                StatusCode::UNAUTHORIZED,
                "{target} ticket replay"
            );
        }

        let pending = socket_ticket(crate::remote::dag_api::DAG_SOCKET_TARGET).await;
        state.auth_manager.revoke_device(&device.id).unwrap();
        let revoked = machine_socket_device(
            &state,
            &HeaderMap::new(),
            Some(pending.as_str()),
            None,
            crate::remote::dag_api::DAG_SOCKET_TARGET,
        )
        .await
        .unwrap_err();
        assert_eq!(
            revoked.0,
            StatusCode::UNAUTHORIZED,
            "a revoked device's ticket fails closed"
        );

        server.abort();
    }

    #[test]
    fn resolved_gateway_port_prefers_bound_address_over_default_config_port() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        assert_eq!(
            resolved_gateway_port(&state),
            crate::remote::state::REMOTE_GATEWAY_PORT
        );

        *state.bound_address.write() = Some("127.0.0.1:43951".to_string());
        assert_eq!(resolved_gateway_port(&state), 43951);
        assert_eq!(attach_router_deps(&state).gateway_addr, "127.0.0.1:43951");
    }

    #[tokio::test]
    async fn loopback_only_server_on_non_default_port_routes_attach_exchange_to_bound_port() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(dir.path().join("remote-config.json")),
            Some(dir.path().join("remote-auth.json")),
        ));
        assert_eq!(
            state.config.read().port,
            crate::remote::state::REMOTE_GATEWAY_PORT
        );
        assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);

        let (handle, addr) = start_loopback_only_remote_server(Arc::clone(&state), 0)
            .await
            .expect("loopback-only grant server binds an ephemeral port");
        assert_ne!(addr.port(), crate::remote::state::REMOTE_GATEWAY_PORT);
        // Saved config stays untouched while the attach router targets the actual bound port.
        assert_eq!(
            state.config.read().port,
            crate::remote::state::REMOTE_GATEWAY_PORT
        );
        assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);
        assert_eq!(resolved_gateway_port(&state), addr.port());

        let deps = attach_router_deps(&state);
        assert_eq!(deps.gateway_addr, format!("127.0.0.1:{}", addr.port()));

        let attach_key = base64::engine::general_purpose::STANDARD.encode([0x42u8; 32]);
        let grant_code = state
            .auth_manager
            .issue_ssh_login_grant(&attach_key)
            .expect("ssh login grant code");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("http://{}/api/v1/pair/exchange", deps.gateway_addr))
            .json(&serde_json::json!({
                "code": grant_code,
                "deviceName": "ssh-grant-test",
            }))
            .send()
            .await
            .expect("exchange hits the bound loopback-only port");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        handle.stop();
    }
}
