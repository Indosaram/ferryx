//! ferryx-relay: the public relay server that brokers WebSocket tunnels
//! between a desktop daemon (behind NAT/firewall) and a remote client.
//!
//! Three endpoints cooperate to build a session:
//!
//! - `GET /tunnel/control`            - the desktop daemon holds this socket
//!   open for the lifetime of the process. The relay uses it to push
//!   incoming-session notifications so the daemon knows when to open a data
//!   channel.
//! - `GET /tunnel/data/:session_id`   - the desktop daemon opens one of these
//!   per session, in response to a control-channel notification.
//! - `GET /tunnel/client/:session_id` - the remote client opens one of these
//!   to attach to the session. Once both the data and client sockets are
//!   present the relay proxies frames between them, bidirectionally, until
//!   either side disconnects.
//!
//! Control channels authenticate by Ed25519 challenge-response, or by a
//! configured legacy Machine Token. Data and client
//! channels are bound to a `session_id` that is only ever handed out over
//! the (already authenticated) control channel, so they do not need to
//! re-present the Machine Token. An authenticated control socket can send
//! `{"type":"AllocateSession"}` to receive a fresh UUID in an
//! `IncomingSessionNotice`. Trusted in-process callers can also issue via
//! `notify_incoming_session`. Unknown IDs are rejected before upgrade;
//! each issued ID accepts exactly one data half and one client half.
//! Sessions still waiting for their second half share a 100-entry budget (20 per
//! machine); paired sessions do not count. Pairing expires after 30 seconds; sends
//! time out after 30 seconds and sessions after their kind's lifetime.

use crate::account::store::SupervisorLeaseRecord;
use crate::account::supervisor_bots::{self as bots, BotError};
use crate::account::supervisor_lease::{self as lease, LeaseError};
use crate::remote::auth::{verify_control_challenge, write_private_json};
use crate::remote::protocol::{
    AccountGrantOfferDelivered, AccountGrantOfferDelivery, ControlAuth, ControlAuthResponse,
    ControlChallenge, PairingState, RegisterPairingPin, RegisterPairingPinAck, SocketTicketRequest,
    SocketTicketResponse, SupervisorBotAck, SupervisorBotCreate, SupervisorBotDelete,
    SupervisorBotList, SupervisorBotOutcome, SupervisorBotRename, SupervisorBotRequest,
    SupervisorHolderLookup, SupervisorLeaseAck, SupervisorLeaseAcquire, SupervisorLeaseOutcome,
    SupervisorLeaseQuery, SupervisorLeaseRelease, SupervisorLeaseRenew, SupervisorLeaseRequest,
    SupervisorTokenClaim, WsBridgeOpen, WsBridgeReady, DAEMON_CAPABILITIES_HEADER,
    DAEMON_WS_BRIDGE_BATCHED_CAPABILITY, SUPERVISOR_LEASE_CAPABILITY,
    SUPERVISOR_LEASE_V2_CAPABILITY, WS_BRIDGE_VERSION,
};
pub use crate::remote::state::DEFAULT_RELAY_URL;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path as AxumPath, Query, RawQuery, State,
    },
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

/// How long a session may sit waiting for its data or client half before
/// the relay gives up and evicts it from the registry.
const SESSION_PAIRING_TIMEOUT: Duration = Duration::from_secs(30);
/// Relay-wide cap on sessions still waiting for their second half. Paired (active) sessions
/// live up to a session lifetime and are bounded by their sockets, so they do not count.
const MAX_PENDING_SESSIONS: usize = 100;
/// Per-machine share of [`MAX_PENDING_SESSIONS`], so one tenant cannot starve the others.
const MAX_PENDING_SESSIONS_PER_MACHINE: usize = 20;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);
/// Lifetime of a spliced remote desktop session. A viewer watches for hours, and the bytes stay
/// end to end encrypted (TLS-PSK inside Noise), so only the one-day ceiling of the maho relay
/// protocol applies.
const REMOTE_DESKTOP_SESSION_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// What an opaque session carries, as the allocating client declared it. Only its lifetime
/// differs; the relay never parses the spliced frames either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionKind {
    #[default]
    Http,
    RemoteDesktop,
}

impl SessionKind {
    /// How long a spliced session of this kind may live.
    pub fn lifetime(self) -> Duration {
        match self {
            SessionKind::Http => SESSION_TRANSFER_TIMEOUT,
            SessionKind::RemoteDesktop => REMOTE_DESKTOP_SESSION_TIMEOUT,
        }
    }
}
const PAIRING_CLAIM_LEASE_DURATION: Duration = Duration::from_secs(45);
const MAX_MESSAGE_SIZE: usize = 64 * 1024;
/// Message limit on the daemon half of a ws-bridge session. The daemon forwards gateway
/// messages whole, so this matches the gateway's largest message (browser screencast) and
/// covers a terminal snapshot that carries the whole history ring as one message. Every other
/// data half keeps [`MAX_MESSAGE_SIZE`].
const WS_BRIDGE_DATA_MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// Most daemon capabilities read from one control upgrade, and the longest one kept.
const MAX_DAEMON_CAPABILITIES: usize = 16;
const MAX_DAEMON_CAPABILITY_LEN: usize = 64;
/// WebSocket read buffers. tungstenite allocates and zero-fills its read buffer once per
/// socket (128 KiB by default) and keeps it for the socket's life, so on a relay holding
/// mostly idle control and pooled data sockets it dominated resident memory. Larger messages
/// still arrive whole: the buffer grows for a frame that needs it.
const CONTROL_READ_BUFFER: usize = 16 * 1024;
const SESSION_READ_BUFFER: usize = 32 * 1024;

/// Interval on which the background reaper sweeps the session registry for
/// entries that have exceeded [`SESSION_PAIRING_TIMEOUT`] without pairing.
const SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(10);
/// Idle data channels kept per machine for HTTP keep-alive reuse. Every fresh
/// channel costs the daemon a notice plus a new TCP/TLS/WebSocket handshake
/// back through the tunnel, so reuse removes several round trips per request.
const DATA_POOL_PER_MACHINE: usize = 4;
/// Shorter than common proxy idle limits (Cloudflare closes idle WebSockets
/// after ~100s), so a pooled channel is dropped before the path silently dies.
const DATA_POOL_IDLE: Duration = Duration::from_secs(50);

/// Interval on which the suspension sweeper re-evaluates the owners of every live control
/// tunnel and relay session and ends remote access for owners whose grace period ended.
/// One minute bounds how far a stopped owner's live streams can outlive the deadline
/// without turning every paid account into a per-second billing query.
const SUSPENSION_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// The close reason every stream ended by the suspension sweeper carries. Clients branch on
/// this exact string.
pub const SUSPENSION_REASON: &str = "REMOTE_SUSPENDED";

/// Arming handle for one session's or one control registration's suspension signal.
///
/// A `watch` channel rather than a queue, so a half that starts draining *after* the sweeper
/// armed still observes the reason: the value is state, and a late reader reads it as its
/// first observation instead of missing it.
type SuspensionSignal = Arc<watch::Sender<Option<String>>>;

fn new_suspension_signal() -> SuspensionSignal {
    Arc::new(watch::channel(None).0)
}

/// Resolves with the reason the suspension sweeper armed for this signal.
///
/// A signal whose session or control registration ended on its own is dropped, which closes
/// the channel; that is ordinary teardown, not a suspension, so this future then never
/// resolves and the caller's normal path continues.
async fn next_suspension_reason(signal: &mut watch::Receiver<Option<String>>) -> String {
    loop {
        if let Some(reason) = signal.borrow_and_update().clone() {
            return reason;
        }
        if signal.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Resolves with an armed suspension reason, or never when this direction does not write to
/// the browser half (which is the half that carries the exact reason).
async fn await_suspension(signal: &mut Option<watch::Receiver<Option<String>>>) -> String {
    match signal {
        Some(signal) => next_suspension_reason(signal).await,
        None => std::future::pending().await,
    }
}

/// Which of the two spliced sockets faces the remote browser.
///
/// Only that half receives the exact suspension reason; the daemon half is torn down by the
/// same close.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserSide {
    /// The half this task reserved first (`WaitingHalf.kind`), passed as `a` to
    /// [`proxy_sockets`].
    Own,
    /// The half handed over by the opposite end, passed as `b` to [`proxy_sockets`].
    Peer,
}

/// How a half's pairing wait ended.
// Short-lived stack value that is matched immediately; boxing the socket would only add an
// allocation per pairing.
#[allow(clippy::large_enum_variant)]
enum PairingWait {
    /// The opposite half arrived; the session is live.
    Paired(WebSocket),
    /// The suspension sweeper ended the session before the opposite half arrived.
    Suspended(String),
    /// The registry entry was retired (pairing deadline) before the opposite half arrived.
    Abandoned,
}

pub const RELAY_STAGE_HEADER: &str = "x-ferryx-relay-stage";
/// Response headers a browser client may read across origins: the relay stage, the
/// replacement bearer token the host gateway answers after a transparent rotation, and the
/// e2e marker on attach allocations.
const RELAY_EXPOSED_HEADERS: &str =
    "x-ferryx-relay-stage, x-ferryx-rotated-token, x-ferryx-relay-e2e";
/// Set on every response to an `?e2e=1` attach allocation.
const RELAY_E2E_HEADER: &str = "x-ferryx-relay-e2e";
pub const RELAY_STAGE_DATA_PAIRING_TIMEOUT: &str = "data_pairing_timeout";
pub const RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT: &str = "upstream_transfer_timeout";

/// Logged once per plaintext relay-proxied request on a relay whose operator opted out of the
/// end-to-end requirement (`FERRYX_RELAY_REQUIRE_E2E=0`), so the remaining clients are visible.
pub(crate) const RELAY_PLAINTEXT_DEPRECATION: &str = "plaintext relay proxy is deprecated and only served because FERRYX_RELAY_REQUIRE_E2E=0; relays refuse it by default, so update this client so it connects end-to-end encrypted (?e2e=1)";
const CLIENT_BUILD_HEADER: &str = "x-ferryx-client-build";
const MAX_CLIENT_BUILD_LEN: usize = 128;

/// Every plaintext relay proxy route refuses with 426 unless the operator sets
/// `FERRYX_RELAY_REQUIRE_E2E=0`.
fn require_e2e_from_env() -> AtomicBool {
    AtomicBool::new(
        !std::env::var("FERRYX_RELAY_REQUIRE_E2E").is_ok_and(|value| value.trim() == "0"),
    )
}

/// The client build a request names: `X-Ferryx-Client-Build`, else `User-Agent`, else
/// `unknown`. Control characters are stripped and the value is bounded so a log line cannot
/// be forged or inflated by the caller.
fn client_build(headers: &HeaderMap) -> String {
    [CLIENT_BUILD_HEADER, "user-agent"]
        .iter()
        .filter_map(|name| headers.get(*name))
        .filter_map(|value| value.to_str().ok())
        .map(|value| {
            value
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_CLIENT_BUILD_LEN)
                .collect::<String>()
        })
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Admits one plaintext relay-proxied request: by default answers 426 `E2E_REQUIRED` before
/// any data channel opens; a relay that opted out (`FERRYX_RELAY_REQUIRE_E2E=0`) logs the
/// deprecation and serves it.
// The refusal is a full `Response`, matching what every caller hands back to axum.
#[allow(clippy::result_large_err)]
fn plaintext_gate(
    state: &RelayState,
    headers: &HeaderMap,
    machine: &str,
    route: &str,
) -> Result<(), Response> {
    if state.inner.require_e2e.load(Ordering::Relaxed) {
        return Err(crate::remote::server::machine_error_with_details(
            StatusCode::UPGRADE_REQUIRED,
            "E2E_REQUIRED",
            "This relay only carries end-to-end encrypted traffic. Update the client or re-pair this device through your Ferryx account.",
            serde_json::Map::new(),
        ));
    }
    let build = client_build(headers);
    tracing::warn!(
        target: "ferryx::relay::e2e",
        client_build = %build,
        machine = %machine,
        route = %route,
        "{}",
        RELAY_PLAINTEXT_DEPRECATION
    );
    #[cfg(test)]
    {
        state
            .inner
            .plaintext_deprecations
            .fetch_add(1, Ordering::Relaxed);
        *state.inner.last_plaintext_build.lock() = Some(build);
    }
    Ok(())
}

fn relay_timeout_response(stage: &'static str) -> Response {
    let mut response = StatusCode::GATEWAY_TIMEOUT.into_response();
    let headers = response.headers_mut();
    headers.insert(RELAY_STAGE_HEADER, HeaderValue::from_static(stage));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(RELAY_STAGE_HEADER),
    );
    response
}

/// Is this forwarded request a non-idempotent reference-chat mutation (submit, stop, answer)?
///
/// The host runs such a transaction on its own task, so once the relay has forwarded the
/// request, losing the answer does not mean the pane was left untouched.
fn reference_chat_mutation(method: &Method, path: &str) -> bool {
    let route = path.split('?').next().unwrap_or_default();
    *method == Method::POST
        && matches!(
            route
                .strip_prefix("/api/v1/")
                .map(|route| route.split('/').collect::<Vec<_>>())
                .as_deref(),
            Some([
                "reference-chat",
                _,
                "submit" | "stop" | "answer" | "control"
            ])
        )
}

/// Pane input and E2E writes have unknown outcomes when their replies are dropped.
/// Wait and events are reads: a dropped reply stays a gateway timeout.
fn agent_control_mutation(method: &Method, path: &str) -> bool {
    let route = path.split('?').next().unwrap_or_default();
    *method == Method::POST
        && matches!(
            route
                .strip_prefix("/api/v1/")
                .map(|route| route.split('/').collect::<Vec<_>>())
                .as_deref(),
            Some([
                "agent-control",
                "sessions",
                _,
                "send" | "answer" | "stop" | "scheduled-send"
            ]) | Some(["agent-control", "inbox", _, "answer"])
                | Some(["worktrees", "commit" | "push" | "land"])
                | Some(["github", "pr", "create" | "merge"])
                | Some(["sessions", _, "stop"])
                | Some(["supervisor", "decisions", _, "answer"])
        )
}

fn outcome_unknown_mutation(method: &Method, path: &str) -> bool {
    reference_chat_mutation(method, path)
        || agent_control_mutation(method, path)
        || structured_chat_mutation(method, path)
        || supervisor_chat_turn(method, path)
}

/// A supervisor chat send runs a harness turn on the holder: a dropped reply after forwarding is
/// outcome-unknown (the client retries with the same `requestId`, which the holder runs once).
fn supervisor_chat_turn(method: &Method, path: &str) -> bool {
    let route = path.split('?').next().unwrap_or_default();
    *method == Method::POST
        && route
            .strip_prefix("/api/v1/")
            .map(|rest| rest.split('/').collect::<Vec<_>>())
            .is_some_and(|parts| {
                matches!(
                    parts.as_slice(),
                    ["supervisor", "chat", "threads", id, "turns"] if !id.is_empty()
                )
            })
}

/// The structured-chat route below `/api/v1/`, split into segments, query dropped.
fn structured_chat_route(path: &str) -> Option<Vec<&str>> {
    let route = path.split('?').next().unwrap_or_default();
    let parts: Vec<&str> = route.strip_prefix("/api/v1/")?.split('/').collect();
    (parts.first() == Some(&"structured-chat")).then_some(parts)
}

/// Every structured-chat write starts, steers or rewrites a provider thread on the host. A
/// dropped reply after forwarding is outcome-unknown: the turn may already be running.
fn structured_chat_mutation(method: &Method, path: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD) && structured_chat_route(path).is_some()
}

/// The events read is a long-poll: the host holds it until a part lands or its own timeout
/// passes, so an idle reply is the expected answer, not a dead channel.
fn structured_chat_long_poll(method: &Method, path: &str) -> bool {
    *method == Method::GET
        && structured_chat_route(path).is_some_and(|parts| {
            matches!(
                parts.as_slice(),
                ["structured-chat", "sessions", _, "events"]
            )
        })
}

/// Whether `path` (with or without its query) is the agent-control `wait` long-poll.
fn agent_control_wait_route(path: &str) -> bool {
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    route.strip_prefix("/api/v1/").is_some_and(|route| {
        matches!(
            route.split('/').collect::<Vec<_>>().as_slice(),
            ["agent-control", "sessions", _, "wait"]
        )
    })
}

/// A `wait` may block for the clamped timeout. The relay budget covers that plus a margin,
/// and never more than five minutes plus that margin.
fn agent_control_wait_budget(path: &str) -> Option<Duration> {
    let (route, query) = path.split_once('?')?;
    if !agent_control_wait_route(route) {
        return None;
    }
    let timeout_ms = query.split('&').find_map(|field| {
        let (key, value) = field.split_once('=')?;
        (key == "timeoutMs")
            .then(|| value.parse::<u64>().ok())
            .flatten()
    })?;
    let clamped = timeout_ms.min(crate::agent_control::policy::AGENT_CONTROL_TIMEOUT_MAX_MS);
    Some(Duration::from_millis(clamped) + Duration::from_secs(15))
}

/// The frozen ScopeResult failure a forwarded reference-chat mutation answers with when the
/// relay lost the host's answer: the host may have typed it, so it is never retried as unsent.
fn reference_chat_outcome_unknown(request_id: &str) -> Response {
    (
        StatusCode::CONFLICT,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "ok": false,
            "error": {
                "code": crate::remote::reference_chat::types::REFERENCE_OUTCOME_UNKNOWN_CODE,
                "message": "the relay lost the host's answer after forwarding the request; it may have been applied",
                "retryable": false,
                "details": serde_json::Value::Null,
            },
            "requestId": request_id,
        })),
    )
        .into_response()
}

/// Notification pushed down the control channel when a client asks to open
/// a new session against this daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingSessionNotice {
    pub session_id: String,
    #[serde(default)]
    pub opaque: bool,
    /// Set only for a daemon that advertised `wsBridgeV2`: the data half carries a raw
    /// WebSocket frame bridge (`WsBridgeOpen`) instead of a byte stream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ws_bridge: bool,
}

/// Which of the two tunnel halves a pending registry entry holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HalfKind {
    Data,
    Client,
    /// The account client's half of a session whose traffic it encrypts end to end. Kept
    /// distinct from `Client` so a plain session can never be taken over the opaque route
    /// and an opaque session can never be taken over the plain one.
    Opaque,
}

/// An issued session, retained through reservation and active transfer.
/// `notify` hands the second socket to the first connection's task.
struct WaitingHalf {
    generation: u64,
    /// Machine that owns this session, and the control generation it was allocated
    /// under. A half offered after the owner reconnects under a new generation must
    /// not attach to a session authorized by the previous one.
    owner: String,
    control_generation: u64,
    created_at: Instant,
    kind: Option<HalfKind>,
    /// True when the allocation asked for the encrypted attach path. The relay then only
    /// ever splices frames for this session and never parses them.
    opaque: bool,
    /// Declared at allocation; selects the splice lifetime.
    session_kind: SessionKind,
    notify: Option<oneshot::Sender<WebSocket>>,
    active: bool,
    /// Armed by the suspension sweeper when the owning account's grace period ended. A live
    /// splice watches this instead of vanishing when its socket is dropped, so the browser
    /// half still receives the exact reason.
    suspension: SuspensionSignal,
    /// Largest message the data half may send: [`WS_BRIDGE_DATA_MAX_MESSAGE`] for a ws-bridge
    /// session, [`MAX_MESSAGE_SIZE`] for every other session.
    data_max_message: usize,
}

/// A data channel whose last HTTP exchange completed cleanly on a keep-alive
/// connection. It stays bound to the control generation that issued it.
struct PooledDataSocket {
    socket: WebSocket,
    control_generation: u64,
    idle_since: Instant,
}

#[derive(Clone)]
struct ControlChannel {
    generation: u64,
    tx: mpsc::Sender<IncomingSessionNotice>,
    /// What the daemon advertised on this control upgrade. It belongs to this generation only:
    /// a reconnect registers a new channel with whatever that upgrade advertised.
    capabilities: Arc<[String]>,
}

impl ControlChannel {
    fn supports(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|offered| offered == capability)
    }
}

/// One control registration: its generation, the session-notice and grant receivers the socket
/// drains, and the channel and grant sender it registered (to bind aliases to exactly itself).
type ControlRegistration = (
    u64,
    mpsc::Receiver<IncomingSessionNotice>,
    mpsc::Receiver<GrantDeliveryRequest>,
    ControlChannel,
    mpsc::Sender<GrantDeliveryRequest>,
);

/// Close reason for a token-authenticated control socket refused because another live daemon
/// already holds the same shared machine token under a different announced machine id.
const MACHINE_TOKEN_IN_USE: &str = "MACHINE_TOKEN_IN_USE";

/// Whether a token-authenticated socket announcing `announced` must be refused instead of
/// replacing the live holder of `token`. Daemons that share one legacy operator token register
/// under it; letting each newcomer replace the holder makes the displaced one's next allocation
/// stale, it reconnects, and the two evict each other forever. The holder is told apart by the
/// machine ids it bound as aliases: a reconnect of the same machine (same announced id) still
/// replaces it, and a holder or newcomer with no machine id keeps the newest-wins behavior.
fn token_held_by_another_machine(
    channels: &HashMap<String, ControlChannel>,
    token: &str,
    announced: Option<&str>,
) -> bool {
    let Some(announced) = announced else {
        return false;
    };
    let Some(holder) = channels.get(token).filter(|holder| !holder.tx.is_closed()) else {
        return false;
    };
    let mut aliases = channels
        .iter()
        .filter(|(name, channel)| channel.generation == holder.generation && *name != token)
        .map(|(name, _)| name.as_str())
        .peekable();
    aliases.peek().is_some() && !aliases.any(|alias| alias == announced)
}

/// The daemon capabilities on a control upgrade: a comma-separated list, bounded in count and
/// length. A missing or unreadable header advertises nothing.
fn daemon_capabilities(headers: &HeaderMap) -> Arc<[String]> {
    headers
        .get(DAEMON_CAPABILITIES_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty() && item.len() <= MAX_DAEMON_CAPABILITY_LEN)
                .take(MAX_DAEMON_CAPABILITIES)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Why a session could not be issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueRejection {
    /// No live control channel is registered for the machine.
    Offline,
    /// The caller's control generation is no longer the machine's live one.
    StaleGeneration,
    /// The pending-session budget (relay-wide or per machine) or the notice queue is full.
    Busy,
}

/// True when another waiting (not yet paired) session for `owner` would exceed a budget.
fn pending_budget_exhausted(sessions: &HashMap<String, WaitingHalf>, owner: &str) -> bool {
    let mut total = 0;
    let mut owned = 0;
    for waiting in sessions.values().filter(|waiting| !waiting.active) {
        total += 1;
        if waiting.owner == owner {
            owned += 1;
        }
    }
    total >= MAX_PENDING_SESSIONS || owned >= MAX_PENDING_SESSIONS_PER_MACHINE
}

/// A sealed account grant on its way to a daemon, with the slot its acknowledgement must
/// fill. The relay only ever carries the sealed blob, never the plaintext pairing token.
pub struct GrantDeliveryRequest {
    pub delivery: AccountGrantOfferDelivery,
    pub ack: oneshot::Sender<AccountGrantOfferDelivered>,
}

/// How long a grant delivery waits for the daemon's acknowledgement before the caller is
/// told the machine did not answer.
pub(crate) const GRANT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ControlRequest {
    AllocateSession {
        #[serde(default)]
        opaque: bool,
    },
    RegisterPairingPin(RegisterPairingPin),
    // Supervisor lease requests. The machine and its account come from the authenticated
    // control socket; a machine id inside the frame is ignored.
    SupervisorLeaseAcquire(SupervisorLeaseAcquire),
    SupervisorLeaseRenew(SupervisorLeaseRenew),
    SupervisorLeaseRelease(SupervisorLeaseRelease),
    SupervisorLeaseQuery(SupervisorLeaseQuery),
    // Supervisor bot registry requests (`supervisorLeaseV2`), authenticated the same way.
    SupervisorBotList(SupervisorBotList),
    SupervisorBotCreate(SupervisorBotCreate),
    SupervisorBotRename(SupervisorBotRename),
    SupervisorBotDelete(SupervisorBotDelete),
    SupervisorHolderLookup(SupervisorHolderLookup),
    SupervisorTokenClaim(SupervisorTokenClaim),
}

struct RegisteredPairing {
    registration: RegisterPairingPin,
    /// The relay's own authenticated control generation at registration time.
    ///
    /// `registration.generation` is the CLIENT's pairing-attempt counter
    /// (relay_client.rs starts it at 0 per coordinator and bumps it per attempt).
    /// The relay allocates control generations from a relay-wide counter that
    /// session allocation also advances, so the two numbers are unrelated and must
    /// never be compared. Only this relay-stamped value may gate a claim.
    control_generation: u64,
    state: PairingState,
    /// Fence token for the active temporary claim lease. Monotonically increasing
    /// so that stale downstream completions or rollbacks cannot touch subsequent claims.
    claim_fence: u64,
    /// Expiry instant of the active claim lease. If a claim lease expires without
    /// being consumed or rolled back, it can be reclaimed if the registration lease is still valid.
    claim_expires_at: Option<Instant>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicPairExchangeRequest {
    pub pin: Option<String>,
    pub code: Option<String>,
    pub pairing_token: Option<String>,
    pub device_name: String,
    #[serde(default)]
    pub installation_id: Option<String>,
    /// The pairing client's attach public key, passed through to the machine's own exchange,
    /// which decides whether to bind it (machine scope only, see `remote/auth.rs`).
    #[serde(default)]
    pub attach_public_key: Option<String>,
}

/// Also cleans up failed upgrades and cancelled connection tasks.
struct SessionGuard {
    armed: bool,
    state: RelayState,
    session_id: String,
    generation: u64,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.remove_pending(&self.session_id, self.generation);
        }
    }
}

/// RAII guard for an in-flight pairing claim lease.
///
/// If downstream exchange fails, times out, or the request future is cancelled,
/// dropping the guard atomically rolls the registration back from `Claimed` to
/// `Ready` (or `Expired` if the pin lease expired). On downstream exchange success,
/// `commit()` transitions the registration to `Consumed`.
struct PairingClaimGuard {
    armed: bool,
    state: RelayState,
    pub machine_id: String,
    pub pin: String,
    pub pairing_token: String,
    pub control_generation: u64,
    pub claim_fence: u64,
}

impl PairingClaimGuard {
    pub fn commit(&mut self) {
        if self.armed {
            self.armed = false;
            self.state.consume_pairing(
                &self.pin,
                &self.pairing_token,
                self.control_generation,
                self.claim_fence,
            );
        }
    }

    pub fn rollback(&mut self) {
        if self.armed {
            self.armed = false;
            self.state.rollback_pairing(
                &self.pin,
                &self.pairing_token,
                self.control_generation,
                self.claim_fence,
            );
        }
    }

    #[cfg(test)]
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PairingClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.rollback_pairing(
                &self.pin,
                &self.pairing_token,
                self.control_generation,
                self.claim_fence,
            );
        }
    }
}

impl std::fmt::Debug for PairingClaimGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingClaimGuard")
            .field("armed", &self.armed)
            .field("machine_id", &self.machine_id)
            .field("pin", &self.pin)
            .field("pairing_token", &self.pairing_token)
            .field("control_generation", &self.control_generation)
            .field("claim_fence", &self.claim_fence)
            .finish()
    }
}

/// Shared relay state: the set of authorized Machine Tokens, the live
/// control channels (one per connected daemon), and the registry of
/// sessions awaiting pairing.
#[derive(Clone)]
pub struct RelayState {
    inner: Arc<RelayInner>,
    paired_tokens: Arc<Mutex<HashMap<(String, String), CachedDeviceToken>>>,
}

struct CachedDeviceToken {
    validated_at: Instant,
}

struct RelayInner {
    machine_tokens: Vec<String>,
    /// Audience this relay announces in its control challenge and requires in the
    /// signed transcript, so a signature is bound to THIS relay.
    ///
    /// Defaults to [`LEGACY_CONTROL_AUDIENCE`]; set from `FERRYX_RELAY_AUDIENCE`
    /// (normally the public origin, e.g. `relay.ferryx.dev`) to stop a signature
    /// captured by one relay from being replayed against another.
    control_audience: String,
    control_channels: Mutex<HashMap<String, ControlChannel>>,
    /// Daemon-ward grant deliveries, keyed by machine. Kept beside `control_channels`
    /// rather than inside it so a control socket's session notices and its grant
    /// deliveries never share a queue, and so tests that build a `ControlChannel`
    /// directly keep working with notices alone.
    grant_channels: Mutex<HashMap<String, mpsc::Sender<GrantDeliveryRequest>>>,
    account_state: Mutex<Option<Arc<crate::account::service::AccountState>>>,
    machine_public_keys: Mutex<HashMap<String, String>>,
    key_store_path: Option<std::path::PathBuf>,
    admission: Mutex<HashMap<IpAddr, AttemptTracker>>,
    pairing_admission: Mutex<HashMap<IpAddr, AttemptTracker>>,
    /// Lockouts from device tokens the machine itself refused. Kept apart from `admission`, so
    /// a stale phone never locks the daemon's control reconnects or attach out of the relay.
    device_token_admission: Mutex<HashMap<IpAddr, AttemptTracker>>,
    pairings: Mutex<HashMap<String, RegisteredPairing>>,
    next_generation: AtomicU64,
    pending_sessions: Mutex<HashMap<String, WaitingHalf>>,
    /// Suspension signals keyed by control generation, so that every alias of one control
    /// tunnel resolves to the same live registration no matter which name the sweeper matched.
    control_suspensions: Mutex<HashMap<u64, SuspensionSignal>>,
    pending_socket_tickets: Mutex<HashMap<String, (String, String, String, u64)>>,
    /// Device tokens a machine recently refused, keyed by (machine, token), so a repeated bad
    /// bearer is answered without opening another data channel to the host.
    rejected_device_tokens: Mutex<HashMap<(String, String), Instant>>,
    /// Lock order: always after `control_channels`.
    data_pool: Mutex<HashMap<String, Vec<PooledDataSocket>>>,
    /// Refuse plaintext relay proxy routes (default; `FERRYX_RELAY_REQUIRE_E2E=0` opts out).
    require_e2e: AtomicBool,
    /// Relay-clock second until which a writable relay refuses supervisor lease acquires by a
    /// machine other than the un-released row's holder: process start + `TTL_SECS` +
    /// `GRACE_SECS`. Another relay (a standby, or the primary before a promotion) may have
    /// answered renewals this relay never saw; their holder stands down before this passes.
    lease_quarantine_until: AtomicU64,
    /// Last supervisor lease request per account machine, in memory only (see [`LeaseContacts`]).
    lease_contacts: LeaseContacts,
    #[cfg(test)]
    spliced_taps: Mutex<HashMap<String, Arc<Mutex<Vec<u8>>>>>,
    /// Browser bridges served on the duplex path, so tests can tell it from the splice.
    #[cfg(test)]
    duplex_bridges: AtomicU64,
    #[cfg(test)]
    plaintext_deprecations: AtomicU64,
    #[cfg(test)]
    last_plaintext_build: Mutex<Option<String>>,
    /// Overrides the periodic `last_seen_at` interval of control channels opened afterwards.
    #[cfg(test)]
    machine_touch_interval: Mutex<Option<Duration>>,
    /// Counts finished periodic `last_seen_at` touches, so tests await one instead of sleeping.
    #[cfg(test)]
    machine_touches: watch::Sender<u64>,
    /// Counts finished control channel unregistrations.
    #[cfg(test)]
    control_unregistrations: watch::Sender<u64>,
}

/// Audience used before challenges carried one.
///
/// A client that predates the audience field signs this constant, so the relay keeps
/// accepting it; a relay that sets a distinct audience no longer shares a transcript
/// with any other deployment.
pub const LEGACY_CONTROL_AUDIENCE: &str = "relay";

const MACHINE_ID_CLAIMED: &str = "Machine ID already claimed by another public key";
const ENROLLMENT_TOKEN_REQUIRED: &str = "Enrollment token required for private relay";

const ADMISSION_WINDOW: Duration = Duration::from_secs(60);
/// Unauthenticated attempts one source IP may make per `ADMISSION_WINDOW`. Every machine behind
/// one NAT shares this budget, and each paired desktop allocates sessions for HTTP, terminal,
/// DAG and remote-desktop streams, so a household of a few Macs needs far more than one
/// client's worth.
const ADMISSION_ATTEMPTS_PER_WINDOW: u32 = 120;
const CONTROL_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an authenticated control socket may send nothing (not even a Ping) before the
/// relay treats it as half-open.
const CONTROL_READ_IDLE: Duration = Duration::from_secs(60);
const DEVICE_TOKEN_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_CACHED_DEVICE_TOKENS: usize = 1_000;
const REJECTED_DEVICE_TOKEN_TTL: Duration = Duration::from_secs(30);
const MAX_REJECTED_DEVICE_TOKENS: usize = 1_000;

/// The relay's verdict on a device token for one machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceTokenCheck {
    Authorized,
    /// The machine refused the token just now.
    Refused,
    /// Refused from the relay's negative cache; the machine was not asked again.
    RefusedCached,
}

struct AttemptTracker {
    started: Instant,
    attempts: u32,
    failures: u32,
    locked_until: Option<Instant>,
}

/// Counts one authentication failure from `ip`; the fifth locks it out for
/// [`ADMISSION_WINDOW`]. Expired trackers are pruned by the session sweeper.
fn record_failure(trackers: &mut HashMap<IpAddr, AttemptTracker>, ip: IpAddr, now: Instant) {
    let tracker = trackers.entry(ip).or_insert(AttemptTracker {
        started: now,
        attempts: 0,
        failures: 0,
        locked_until: None,
    });
    tracker.failures += 1;
    if tracker.failures >= 5 {
        tracker.locked_until = Some(now + ADMISSION_WINDOW);
    }
}

fn current_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_secs()
}

/// Outcome of offering a socket to the pairing registry.
enum PairingOutcome {
    /// The opposite half is reserved; send it the socket after upgrade.
    HandOff(oneshot::Sender<WebSocket>),
    /// The first half is reserved and awaits the counterpart after upgrade.
    Waiting { rx: oneshot::Receiver<WebSocket> },
}

impl RelayState {
    pub fn new(machine_tokens: Vec<String>) -> Self {
        let path = std::env::var_os("FERRYX_RELAY_KEY_FILE")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("FERRYX_RELAY_DATA_DIR")
                    .map(|dir| std::path::PathBuf::from(dir).join("machine_keys.json"))
            })
            .or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(|dir| {
                        std::path::PathBuf::from(dir).join(".ferryx/relay/machine_keys.json")
                    })
            })
            .expect("Cannot resolve relay machine key store");
        Self::new_with_key_store(machine_tokens, path)
            .expect("Failed to load relay machine key store")
    }

    pub fn new_with_key_store(
        machine_tokens: Vec<String>,
        path: impl AsRef<std::path::Path>,
    ) -> std::io::Result<Self> {
        Self::with_key_store(machine_tokens, Some(path.as_ref().to_path_buf()))
    }

    /// Builds a relay that announces and verifies `audience`.
    ///
    /// Normally the deployment's public origin. Binding it makes a control
    /// signature usable only against this relay.
    pub fn new_with_audience(
        machine_tokens: Vec<String>,
        path: impl AsRef<std::path::Path>,
        audience: impl Into<String>,
    ) -> std::io::Result<Self> {
        let state = Self::with_key_store(machine_tokens, Some(path.as_ref().to_path_buf()))?;
        let keys = state.inner.machine_public_keys.lock().clone();
        Ok(Self {
            paired_tokens: Arc::clone(&state.paired_tokens),
            inner: Arc::new(RelayInner {
                control_audience: audience.into(),
                machine_tokens: state.inner.machine_tokens.clone(),
                control_channels: Mutex::new(HashMap::new()),
                grant_channels: Mutex::new(HashMap::new()),
                account_state: Mutex::new(None),
                machine_public_keys: Mutex::new(keys),
                key_store_path: state.inner.key_store_path.clone(),
                admission: Mutex::new(HashMap::new()),
                pairing_admission: Mutex::new(HashMap::new()),
                device_token_admission: Mutex::new(HashMap::new()),
                pairings: Mutex::new(HashMap::new()),
                next_generation: AtomicU64::new(1),
                pending_sessions: Mutex::new(HashMap::new()),
                control_suspensions: Mutex::new(HashMap::new()),
                pending_socket_tickets: Mutex::new(HashMap::new()),
                rejected_device_tokens: Mutex::new(HashMap::new()),
                data_pool: Mutex::new(HashMap::new()),
                require_e2e: require_e2e_from_env(),
                lease_quarantine_until: AtomicU64::new(
                    state.inner.lease_quarantine_until.load(Ordering::Relaxed),
                ),
                lease_contacts: LeaseContacts::default(),
                #[cfg(test)]
                spliced_taps: Mutex::new(HashMap::new()),
                #[cfg(test)]
                duplex_bridges: AtomicU64::new(0),
                #[cfg(test)]
                plaintext_deprecations: AtomicU64::new(0),
                #[cfg(test)]
                last_plaintext_build: Mutex::new(None),
                #[cfg(test)]
                machine_touch_interval: Mutex::new(None),
                #[cfg(test)]
                machine_touches: watch::channel(0).0,
                #[cfg(test)]
                control_unregistrations: watch::channel(0).0,
            }),
        })
    }

    fn with_key_store(
        machine_tokens: Vec<String>,
        key_store_path: Option<std::path::PathBuf>,
    ) -> std::io::Result<Self> {
        let keys: HashMap<String, String> =
            match key_store_path.as_ref().map(std::fs::read).transpose() {
                Ok(Some(bytes)) => serde_json::from_slice(&bytes)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
                Ok(None) => HashMap::new(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
                Err(error) => return Err(error),
            };
        // A persisted record is an authorization decision, so reject a store that cannot
        // be trusted rather than loading entries that would admit or lock out a machine.
        // Keys are base64-encoded Ed25519 public keys (32 bytes -> 44 chars with padding).
        if let Some((machine, _)) = keys.iter().find(|(machine, key)| {
            machine.is_empty() || key.is_empty() || !crate::remote::auth::is_valid_public_key(key)
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Invalid machine ownership record for {machine}"),
            ));
        }
        Ok(Self {
            paired_tokens: Arc::new(Mutex::new(HashMap::new())),
            inner: Arc::new(RelayInner {
                machine_tokens,
                control_audience: std::env::var("FERRYX_RELAY_AUDIENCE")
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| LEGACY_CONTROL_AUDIENCE.to_string()),
                next_generation: AtomicU64::new(1),
                control_channels: Mutex::new(HashMap::new()),
                grant_channels: Mutex::new(HashMap::new()),
                account_state: Mutex::new(None),
                machine_public_keys: Mutex::new(keys),
                key_store_path,
                admission: Mutex::new(HashMap::new()),
                pairing_admission: Mutex::new(HashMap::new()),
                device_token_admission: Mutex::new(HashMap::new()),
                pairings: Mutex::new(HashMap::new()),
                pending_sessions: Mutex::new(HashMap::new()),
                control_suspensions: Mutex::new(HashMap::new()),
                pending_socket_tickets: Mutex::new(HashMap::new()),
                rejected_device_tokens: Mutex::new(HashMap::new()),
                data_pool: Mutex::new(HashMap::new()),
                require_e2e: require_e2e_from_env(),
                lease_quarantine_until: AtomicU64::new(lease_quarantine_end(current_time_secs())),
                lease_contacts: LeaseContacts::default(),
                #[cfg(test)]
                spliced_taps: Mutex::new(HashMap::new()),
                #[cfg(test)]
                duplex_bridges: AtomicU64::new(0),
                #[cfg(test)]
                plaintext_deprecations: AtomicU64::new(0),
                #[cfg(test)]
                last_plaintext_build: Mutex::new(None),
                #[cfg(test)]
                machine_touch_interval: Mutex::new(None),
                #[cfg(test)]
                machine_touches: watch::channel(0).0,
                #[cfg(test)]
                control_unregistrations: watch::channel(0).0,
            }),
        })
    }
}

/// End of the startup lease quarantine for a relay started at `started_at`: the longest a
/// holder can keep running on a renew another relay answered before this one started.
fn lease_quarantine_end(started_at: u64) -> u64 {
    started_at + lease::TTL_SECS + lease::GRACE_SECS
}

/// How long a machine's last lease request keeps it in `leaseCapableMachines`. Long enough
/// that a standby whose owner stopped its hub (it sends nothing) or a laptop asleep for a few
/// days still counts; a relay restart forgets every contact until each machine speaks again.
pub const LEASE_CONTACT_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

/// Machines that spoke the lease protocol to this relay, keyed by account, supervisor bot and
/// relay machine id, with the relay-clock time of their last enrolled lease request for that
/// bot. In memory only.
#[derive(Default)]
struct LeaseContacts(Mutex<HashMap<(String, String, String), u64>>);

impl LeaseContacts {
    /// Records `machine_id`'s lease request for bot `supervisor_id` at `now` and returns the
    /// machines seen for that bot of the account within [`LEASE_CONTACT_WINDOW_SECS`], sorted;
    /// contacts past the window are dropped.
    fn note(&self, user_id: &str, supervisor_id: &str, machine_id: &str, now: u64) -> Vec<String> {
        let mut contacts = self.0.lock();
        contacts.retain(|_, seen| now.saturating_sub(*seen) <= LEASE_CONTACT_WINDOW_SECS);
        let seen = contacts
            .entry((
                user_id.to_owned(),
                supervisor_id.to_owned(),
                machine_id.to_owned(),
            ))
            .or_insert(now);
        *seen = (*seen).max(now);
        let mut machines: Vec<String> = contacts
            .keys()
            .filter(|(user, bot, _)| user == user_id && bot == supervisor_id)
            .map(|(_, _, machine)| machine.clone())
            .collect();
        machines.sort();
        machines
    }
}

/// Refusal code when `reservedFor` names a machine outside the releasing machine's account.
pub const LEASE_RESERVED_FOR_FOREIGN_MACHINE: &str = "LEASE_RESERVED_FOR_FOREIGN_MACHINE";

/// Reason a read-only standby gives for acquire and release.
const LEASE_READ_ONLY: &str = crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE;

fn lease_ack(request_id: String, outcome: SupervisorLeaseOutcome) -> SupervisorLeaseAck {
    SupervisorLeaseAck {
        request_id,
        outcome,
        fence: None,
        holder_machine_id: None,
        holder_label: None,
        expires_in_secs: None,
        previous_expires_in_secs: None,
        checkpoint_id: None,
        account_machine_count: None,
        reason_code: None,
        lease_capable_machines: None,
        released: None,
        no_holder: None,
    }
}

fn lease_reason(ack: SupervisorLeaseAck, code: &str) -> SupervisorLeaseAck {
    SupervisorLeaseAck {
        reason_code: Some(code.to_string()),
        ..ack
    }
}

fn lease_error_ack(request_id: String, error: &LeaseError) -> SupervisorLeaseAck {
    let (outcome, code) = match error {
        LeaseError::Unsupported => (
            SupervisorLeaseOutcome::Unavailable,
            lease::LEASE_UNSUPPORTED,
        ),
        // The standby marker appeared between the read-only check and the write.
        LeaseError::Store(message) if message.starts_with(LEASE_READ_ONLY) => {
            (SupervisorLeaseOutcome::Unavailable, LEASE_READ_ONLY)
        }
        LeaseError::Store(_) => {
            tracing::warn!(%error, "supervisor lease store error");
            (SupervisorLeaseOutcome::Unavailable, error.code())
        }
        _ => (SupervisorLeaseOutcome::Refused, error.code()),
    };
    lease_reason(lease_ack(request_id, outcome), code)
}

/// One `machines` row, read inside the lease connection instead of loading the whole store.
struct LeaseMachine {
    user_id: String,
    public_key: String,
    display_name: String,
}

fn lease_machine(
    conn: &rusqlite::Connection,
    machine_id: &str,
) -> Result<Option<LeaseMachine>, LeaseError> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT user_id, public_key, display_name FROM machines WHERE machine_id = ?1",
        rusqlite::params![machine_id],
        |row| {
            Ok(LeaseMachine {
                user_id: row.get(0)?,
                public_key: row.get(1)?,
                display_name: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(|error| LeaseError::Store(format!("Failed to read lease machine: {error}")))
}

/// The account of the socket's machine: its enrolled record must carry the very key the
/// control socket proved, so an operator-token enrollment of a foreign key under an account
/// machine's id never speaks for that account.
fn lease_owner(
    conn: &rusqlite::Connection,
    machine_id: &str,
    public_key: &str,
) -> Result<String, LeaseError> {
    match lease_machine(conn, machine_id)? {
        Some(machine) if machine.public_key == public_key => Ok(machine.user_id),
        _ => Err(LeaseError::NotEnrolled),
    }
}

fn account_machine_count(conn: &rusqlite::Connection, user_id: &str) -> Result<u32, LeaseError> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM machines WHERE user_id = ?1",
            rusqlite::params![user_id],
            |row| row.get(0),
        )
        .map_err(|error| LeaseError::Store(format!("Failed to count account machines: {error}")))?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Fills the holder fields of `ack` from `row`, and for a released row how it was released (a
/// move's reservation target, by id and label, and the time left of it); `expires_at` overrides
/// the row's expiry (the startup quarantine's expiry).
fn describe_lease(
    conn: &rusqlite::Connection,
    user_id: &str,
    ack: SupervisorLeaseAck,
    row: Option<&SupervisorLeaseRecord>,
    expires_at: Option<u64>,
    now: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let Some(row) = row else {
        return Ok(ack);
    };
    let holder_label = lease_machine(conn, &row.holder_machine_id)?
        .filter(|machine| machine.user_id == user_id)
        .map(|machine| machine.display_name);
    let mut released = if row.released {
        lease::release_report(row, lease::relay_epoch(conn)?, now)
    } else {
        None
    };
    if let Some(released) = released.as_mut() {
        if let Some(target) = released.reserved_for.as_deref() {
            released.reserved_for_label = lease_machine(conn, target)?
                .filter(|machine| machine.user_id == user_id)
                .map(|machine| machine.display_name);
        }
    }
    Ok(SupervisorLeaseAck {
        released,
        fence: Some(row.fence),
        holder_machine_id: Some(row.holder_machine_id.clone()),
        holder_label,
        expires_in_secs: Some(expires_at.unwrap_or(row.expires_at).saturating_sub(now)),
        checkpoint_id: row.checkpoint_id.clone(),
        ..ack
    })
}

/// While the startup quarantine runs, the expiry a writable relay reports to `machine_id` for an
/// un-released row held by another machine (in any epoch): late enough that
/// `expires_at + GRACE_SECS` is not before the quarantine end. `None` for the row's own holder,
/// a released row, no row, or once the quarantine passed.
fn quarantined_expiry(
    row: Option<&SupervisorLeaseRecord>,
    machine_id: &str,
    quarantine_until: u64,
    now: u64,
) -> Option<u64> {
    row.filter(|row| !row.released && row.holder_machine_id != machine_id && now < quarantine_until)
        .map(|row| {
            row.expires_at
                .max(quarantine_until.saturating_sub(lease::GRACE_SECS))
        })
}

/// A query answers `granted` when the asking machine holds a live lease, `refused` with
/// `LEASE_HELD` when another machine does, and `released` when the lease is free.
fn query_outcome(
    machine_id: &str,
    row: Option<&SupervisorLeaseRecord>,
    expires_at: Option<u64>,
    epoch: u64,
    now: u64,
) -> (SupervisorLeaseOutcome, Option<&'static str>) {
    match row {
        Some(row)
            if !row.released
                && lease::fence_epoch(row.fence) == epoch
                && now
                    < expires_at
                        .unwrap_or(row.expires_at)
                        .saturating_add(lease::GRACE_SECS) =>
        {
            if row.holder_machine_id == machine_id {
                (SupervisorLeaseOutcome::Granted, None)
            } else {
                (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD"))
            }
        }
        _ => (SupervisorLeaseOutcome::Released, None),
    }
}

/// Answers one lease request on the writable primary, inside one lease transaction.
/// `quarantine_until` is this relay's startup quarantine end (`lease_quarantine_until`).
fn primary_lease_step(
    conn: &rusqlite::Connection,
    contacts: &LeaseContacts,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorLeaseRequest,
    now: u64,
    quarantine_until: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let epoch = lease::relay_epoch(conn)?;
    let user_id = lease_owner(conn, machine_id, public_key)?;
    let supervisor = request.supervisor_id();
    // An unknown or deleted bot is refused before anything is recorded for it.
    if !bots::is_live(conn, &user_id, supervisor)? {
        return Err(LeaseError::UnknownSupervisor);
    }
    let previous = lease::current(conn, &user_id, supervisor)?;
    let base = SupervisorLeaseAck {
        account_machine_count: Some(account_machine_count(conn, &user_id)?),
        lease_capable_machines: Some(contacts.note(&user_id, supervisor, machine_id, now)),
        ..lease_ack(
            request.request_id().to_string(),
            SupervisorLeaseOutcome::Refused,
        )
    };
    let refuse = |code: &str| {
        describe_lease(
            conn,
            &user_id,
            lease_reason(base.clone(), code),
            previous.as_ref(),
            None,
            now,
        )
    };
    match request {
        SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => {
            // Right after start no other machine may take the row, not even with `force`: a
            // standby may have renewed its holder in a way the recorded expiry does not show.
            if let Some(expires_at) =
                quarantined_expiry(previous.as_ref(), machine_id, quarantine_until, now)
            {
                let ack = lease_reason(base.clone(), "LEASE_HELD");
                return describe_lease(
                    conn,
                    &user_id,
                    ack,
                    previous.as_ref(),
                    Some(expires_at),
                    now,
                );
            }
            match lease::acquire(
                conn,
                &user_id,
                supervisor,
                machine_id,
                now,
                acquire.checkpoint_id.as_deref(),
                acquire.force,
            ) {
                Ok(granted) => {
                    // A new fence displaced the previous row. Its holder may still believe it
                    // holds until its own expiry plus grace; a released row stood down already.
                    // Until the startup quarantine ends, a holder this relay never saw (renewed
                    // through a standby, or newer than a restored replica) may still run. That
                    // holds for the row's own holder re-acquiring too: a replica that missed an
                    // A->B takeover restores A's row, and B may still run for up to a TTL.
                    let previous_expires_in_secs = previous
                        .as_ref()
                        .filter(|row| row.fence != granted.fence)
                        .map(|row| {
                            let row_based = if row.released {
                                0
                            } else {
                                row.expires_at
                                    .saturating_add(lease::GRACE_SECS)
                                    .saturating_sub(now)
                            };
                            row_based.max(quarantine_until.saturating_sub(now))
                        });
                    let ack = SupervisorLeaseAck {
                        outcome: SupervisorLeaseOutcome::Granted,
                        previous_expires_in_secs,
                        ..base.clone()
                    };
                    describe_lease(conn, &user_id, ack, Some(&granted), None, now)
                }
                Err(
                    error @ (LeaseError::Held { .. }
                    | LeaseError::Reserved { .. }
                    | LeaseError::CheckpointMismatch { .. }
                    | LeaseError::FenceExhausted),
                ) => refuse(error.code()),
                Err(error) => Err(error),
            }
        }
        SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => {
            match lease::renew(
                conn,
                &user_id,
                supervisor,
                machine_id,
                renew.fence,
                now,
                renew.checkpoint_id.as_deref(),
            ) {
                Ok(renewed) => {
                    let ack = SupervisorLeaseAck {
                        outcome: SupervisorLeaseOutcome::Renewed,
                        ..base.clone()
                    };
                    describe_lease(conn, &user_id, ack, Some(&renewed), None, now)
                }
                Err(error @ LeaseError::NotHolder) => refuse(error.code()),
                Err(error) => Err(error),
            }
        }
        SupervisorLeaseRequest::SupervisorLeaseRelease(release) => {
            if let Some(target) = release.reserved_for.as_deref() {
                // The reservation may only name a machine enrolled to the same account.
                let same_account =
                    lease_machine(conn, target)?.is_some_and(|machine| machine.user_id == user_id);
                if !same_account {
                    return refuse(LEASE_RESERVED_FOR_FOREIGN_MACHINE);
                }
            }
            let checkpoint = release.checkpoint_id.as_deref();
            let released = match release.reserved_for.as_deref() {
                Some(target) => lease::release_to(
                    conn,
                    &user_id,
                    supervisor,
                    machine_id,
                    release.fence,
                    now,
                    checkpoint,
                    target,
                )?,
                None => lease::release(
                    conn,
                    &user_id,
                    supervisor,
                    machine_id,
                    release.fence,
                    now,
                    checkpoint,
                )?,
            };
            if !released {
                return refuse(LeaseError::NotHolder.code());
            }
            let row = lease::current(conn, &user_id, supervisor)?;
            let ack = SupervisorLeaseAck {
                outcome: SupervisorLeaseOutcome::Released,
                ..base.clone()
            };
            describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
        }
        SupervisorLeaseRequest::SupervisorLeaseQuery(query) => {
            let quarantined =
                quarantined_expiry(previous.as_ref(), machine_id, quarantine_until, now);
            let (outcome, code) = match quarantined {
                // Held for everyone but the row's holder until the quarantine ends, in any epoch.
                Some(_) => (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD")),
                None => query_outcome(machine_id, previous.as_ref(), None, epoch, now),
            };
            // A free lease: how long, and who told the owner (the asker, if it just did and
            // nobody did before it).
            let no_holder = (outcome == SupervisorLeaseOutcome::Released)
                .then(|| {
                    lease::no_holder_span(
                        conn,
                        &user_id,
                        supervisor,
                        previous.as_ref(),
                        now,
                        query.no_holder_reported.then_some(machine_id),
                    )
                })
                .transpose()?;
            let ack = SupervisorLeaseAck {
                outcome,
                reason_code: code.map(str::to_string),
                no_holder,
                ..base.clone()
            };
            describe_lease(conn, &user_id, ack, previous.as_ref(), quarantined, now)
        }
    }
}

/// The lease capabilities an account-enabled relay advertises for the store in `dir`:
/// `supervisorLeaseV1` always, and `supervisorLeaseV2` only when the store has the bot
/// registry. A read-only replica that predates schema v9 knows bot `default` only, and a client
/// that believed it served bots would read every other bot as deleted.
fn supervisor_lease_capabilities(dir: &std::path::Path) -> Vec<String> {
    let mut capabilities = vec![SUPERVISOR_LEASE_CAPABILITY.to_string()];
    match lease::lease_read(dir, |conn| bots::registry_exists(conn)) {
        Ok(true) => capabilities.push(SUPERVISOR_LEASE_V2_CAPABILITY.to_string()),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "supervisor bot registry check failed; not advertising v2")
        }
    }
    capabilities
}

/// Advances the supervisor lease epoch of the account store in `dir` and returns the new epoch.
///
/// A standby promotion runs this (`ferryx-relay bump-lease-epoch`) after the relay is stopped
/// and the read-only marker is gone, before the relay starts writable, so every fence the old
/// primary issued is below every fence the promoted relay grants. Refused while the marker is
/// still present.
pub fn bump_supervisor_lease_epoch(dir: &std::path::Path) -> Result<u64, String> {
    lease::lease_transaction(dir, |tx| lease::bump_relay_epoch(tx))
        .map_err(|error: LeaseError| error.to_string())
}

impl RelayState {
    /// Answers one supervisor lease request from the control socket of `machine_id`.
    ///
    /// `machine_id` is the identity the control socket proved; only an Ed25519-bound socket
    /// (one with a key in the machine registry) can act on a lease. `now` is the relay's clock.
    fn answer_supervisor_lease(
        &self,
        machine_id: &str,
        request: &SupervisorLeaseRequest,
        now: u64,
    ) -> SupervisorLeaseAck {
        let request_id = request.request_id().to_string();
        let Some(account) = self.account_state() else {
            return lease_reason(
                lease_ack(request_id, SupervisorLeaseOutcome::Unavailable),
                lease::LEASE_UNSUPPORTED,
            );
        };
        if !bots::is_valid_supervisor_id(request.supervisor_id()) {
            return lease_reason(
                lease_ack(request_id, SupervisorLeaseOutcome::Refused),
                BotError::InvalidId.code(),
            );
        }
        let public_key = self
            .inner
            .machine_public_keys
            .lock()
            .get(machine_id)
            .cloned();
        let Some(public_key) = public_key else {
            return lease_error_ack(request_id, &LeaseError::NotEnrolled);
        };
        let result = if account.is_read_only() {
            answer_standby_lease(
                &account.data_dir,
                &self.inner.lease_contacts,
                machine_id,
                &public_key,
                request,
                now,
            )
        } else {
            let quarantine_until = self.inner.lease_quarantine_until.load(Ordering::Relaxed);
            lease::lease_transaction(&account.data_dir, |tx| {
                primary_lease_step(
                    tx,
                    &self.inner.lease_contacts,
                    machine_id,
                    &public_key,
                    request,
                    now,
                    quarantine_until,
                )
            })
        };
        result.unwrap_or_else(|error| lease_error_ack(request_id, &error))
    }

    /// Answers one supervisor bot registry request from the control socket of `machine_id`,
    /// authenticated like a lease request. A list or holder lookup is a read and works on a
    /// read-only standby; every change needs the writable primary.
    fn answer_supervisor_bot(
        &self,
        machine_id: &str,
        request: &SupervisorBotRequest,
        now: u64,
    ) -> SupervisorBotAck {
        let request_id = request.request_id().to_string();
        let Some(account) = self.account_state() else {
            return bot_reason(
                bot_ack(request_id, SupervisorBotOutcome::Unavailable),
                lease::LEASE_UNSUPPORTED,
            );
        };
        let public_key = self
            .inner
            .machine_public_keys
            .lock()
            .get(machine_id)
            .cloned();
        let Some(public_key) = public_key else {
            return bot_reason(
                bot_ack(request_id, SupervisorBotOutcome::Refused),
                LeaseError::NotEnrolled.code(),
            );
        };
        // A read-only relay still lists; the machine reports what it hosts again next session.
        let read = match request {
            SupervisorBotRequest::SupervisorBotList(list) => {
                list.hosting.is_none() || account.is_read_only()
            }
            SupervisorBotRequest::SupervisorHolderLookup(_) => true,
            _ => false,
        };
        let result = if read {
            lease::lease_read(&account.data_dir, |conn| {
                supervisor_bot_step(conn, machine_id, &public_key, request, true, now)
            })
        } else if account.is_read_only() {
            return bot_reason(
                bot_ack(request_id, SupervisorBotOutcome::Unavailable),
                LEASE_READ_ONLY,
            );
        } else {
            lease::lease_transaction(&account.data_dir, |tx| {
                supervisor_bot_step(tx, machine_id, &public_key, request, false, now)
            })
        };
        result.unwrap_or_else(|error| bot_error_ack(request_id, &error))
    }
}

/// A read-only standby refuses acquire and release, and never extends a lease: the primary
/// never learns of a standby renew, so a lease kept alive past the replicated `expires_at` could
/// overlap a takeover after failback.
///
/// A renew re-reads the replicated row. If the row is released, names another machine or
/// fence, or the fence is not in the current epoch, it is refused with `LEASE_NOT_HOLDER`.
/// Otherwise, on this relay's clock:
/// - `now + TTL_SECS <= expires_at`: `renewed`. A daemon treats `renewed` as valid for
///   `TTL_SECS` (less its margin) from when it sent the renew, so its deadline stays at or
///   before the replicated expiry.
/// - `now < expires_at`: `unavailable` with `ACCOUNT_STORE_READ_ONLY`. The holder keeps the
///   deadline of its last grant (always before `expires_at`) and stands down when it passes.
/// - after `expires_at`: refused with `LEASE_NOT_HOLDER`, so the holder stands down at once.
///
/// Every ack reports the replicated `expires_at`, never a later one; a query reports the
/// replicated row as is. Renews and queries record the machine in `contacts`; acquire and
/// release are refused before the machine is resolved, so they record no contact.
fn answer_standby_lease(
    dir: &std::path::Path,
    contacts: &LeaseContacts,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorLeaseRequest,
    now: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let request_id = request.request_id().to_string();
    if matches!(
        request,
        SupervisorLeaseRequest::SupervisorLeaseAcquire(_)
            | SupervisorLeaseRequest::SupervisorLeaseRelease(_)
    ) {
        return Ok(lease_reason(
            lease_ack(request_id, SupervisorLeaseOutcome::Unavailable),
            LEASE_READ_ONLY,
        ));
    }
    lease::lease_read(dir, |conn| {
        let epoch = lease::relay_epoch(conn)?;
        let user_id = lease_owner(conn, machine_id, public_key)?;
        let supervisor = request.supervisor_id();
        if !bots::is_live(conn, &user_id, supervisor)? {
            return Err(LeaseError::UnknownSupervisor);
        }
        let row = lease::current(conn, &user_id, supervisor)?;
        let base = SupervisorLeaseAck {
            account_machine_count: Some(account_machine_count(conn, &user_id)?),
            lease_capable_machines: Some(contacts.note(&user_id, supervisor, machine_id, now)),
            ..lease_ack(request_id, SupervisorLeaseOutcome::Refused)
        };
        match request {
            SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => {
                let held = row.as_ref().filter(|row| {
                    !row.released
                        && row.holder_machine_id == machine_id
                        && row.fence == renew.fence
                        && lease::fence_epoch(renew.fence) == epoch
                });
                let ack = match held {
                    Some(row) if now.saturating_add(lease::TTL_SECS) <= row.expires_at => {
                        SupervisorLeaseAck {
                            outcome: SupervisorLeaseOutcome::Renewed,
                            ..base
                        }
                    }
                    Some(row) if now < row.expires_at => lease_reason(
                        SupervisorLeaseAck {
                            outcome: SupervisorLeaseOutcome::Unavailable,
                            ..base
                        },
                        LEASE_READ_ONLY,
                    ),
                    _ => lease_reason(base, LeaseError::NotHolder.code()),
                };
                describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
            }
            _ => {
                let (outcome, code) = query_outcome(machine_id, row.as_ref(), None, epoch, now);
                // A read-only replica reports the span as replicated and records no reporter.
                let no_holder = (outcome == SupervisorLeaseOutcome::Released)
                    .then(|| {
                        lease::no_holder_span(conn, &user_id, supervisor, row.as_ref(), now, None)
                    })
                    .transpose()?;
                let ack = SupervisorLeaseAck {
                    outcome,
                    reason_code: code.map(str::to_string),
                    no_holder,
                    ..base
                };
                describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
            }
        }
    })
}

/// Answers a lease request off the async runtime and sends the ack; `false` ends the socket.
async fn send_supervisor_lease_ack(
    socket: &mut WebSocket,
    state: &RelayState,
    machine_id: &str,
    request: SupervisorLeaseRequest,
) -> bool {
    let request_id = request.request_id().to_string();
    let lease_state = state.clone();
    let machine = machine_id.to_string();
    let ack = match crate::ipc::run_blocking(move || {
        Ok(lease_state.answer_supervisor_lease(&machine, &request, current_time_secs()))
    })
    .await
    {
        Ok(ack) => ack,
        Err(error) => {
            tracing::warn!(%error, "supervisor lease request failed");
            lease_reason(
                lease_ack(request_id, SupervisorLeaseOutcome::Unavailable),
                LeaseError::Store(String::new()).code(),
            )
        }
    };
    let Ok(payload) = serde_json::to_string(&ack) else {
        return true;
    };
    matches!(
        timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await,
        Ok(Ok(()))
    )
}

fn bot_ack(request_id: String, outcome: SupervisorBotOutcome) -> SupervisorBotAck {
    SupervisorBotAck {
        request_id,
        outcome,
        bots: None,
        bot: None,
        reason_code: None,
        conflict: None,
        claim_revision: None,
    }
}

fn bot_reason(ack: SupervisorBotAck, code: &str) -> SupervisorBotAck {
    SupervisorBotAck {
        reason_code: Some(code.to_string()),
        ..ack
    }
}

fn bot_error_ack(request_id: String, error: &BotError) -> SupervisorBotAck {
    let (outcome, code) = match error {
        BotError::Unsupported => (SupervisorBotOutcome::Unavailable, error.code()),
        // The standby marker appeared between the read-only check and the write.
        BotError::Store(message) if message.starts_with(LEASE_READ_ONLY) => {
            (SupervisorBotOutcome::Unavailable, LEASE_READ_ONLY)
        }
        BotError::Store(_) => {
            tracing::warn!(%error, "supervisor bot store error");
            (SupervisorBotOutcome::Unavailable, error.code())
        }
        _ => (SupervisorBotOutcome::Refused, error.code()),
    };
    let conflict = match error {
        BotError::TokenInUse(conflict) => Some(conflict.clone()),
        _ => None,
    };
    SupervisorBotAck {
        conflict,
        ..bot_reason(bot_ack(request_id, outcome), code)
    }
}

/// Answers one bot registry request for the account of the socket's machine on `conn` (the
/// lease transaction for a change, a plain read connection for a list or holder lookup). Never
/// records a lease contact: a holder lookup is not a lease request.
fn supervisor_bot_step(
    conn: &rusqlite::Connection,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorBotRequest,
    read: bool,
    now: u64,
) -> Result<SupervisorBotAck, BotError> {
    let ok = bot_ack(request.request_id().to_string(), SupervisorBotOutcome::Ok);
    let user_id = match lease_owner(conn, machine_id, public_key) {
        Ok(user_id) => user_id,
        Err(error @ LeaseError::NotEnrolled) => {
            return Ok(bot_reason(
                SupervisorBotAck {
                    outcome: SupervisorBotOutcome::Refused,
                    ..ok
                },
                error.code(),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    Ok(match request {
        SupervisorBotRequest::SupervisorBotList(list) => {
            if let Some(hosting) = list.hosting.as_deref().filter(|_| !read) {
                let bot = Some(hosting).filter(|bot| !bot.is_empty());
                bots::record_hosting(conn, &user_id, machine_id, bot)?;
            }
            SupervisorBotAck {
                bots: Some(bots::list(conn, &user_id, now)?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotCreate(create) => {
            let created = bots::create(conn, &user_id, &create.name, now)?;
            SupervisorBotAck {
                bot: Some(bots::holder_lookup(
                    conn,
                    &user_id,
                    &created.supervisor_id,
                    now,
                )?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotRename(rename) => {
            bots::rename(conn, &user_id, &rename.supervisor_id, &rename.name, now)?;
            SupervisorBotAck {
                bot: Some(bots::holder_lookup(
                    conn,
                    &user_id,
                    &rename.supervisor_id,
                    now,
                )?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotDelete(delete) => {
            bots::delete(conn, &user_id, &delete.supervisor_id, now)?;
            ok
        }
        SupervisorBotRequest::SupervisorHolderLookup(lookup) => SupervisorBotAck {
            bot: Some(bots::holder_lookup(
                conn,
                &user_id,
                &lookup.supervisor_id,
                now,
            )?),
            ..ok
        },
        SupervisorBotRequest::SupervisorTokenClaim(claim) => {
            let revision = bots::claim_tokens(
                conn,
                &user_id,
                &claim.supervisor_id,
                &claim.fingerprints,
                now,
            )?;
            if claim.replace {
                bots::release_other_tokens(
                    conn,
                    &user_id,
                    &claim.supervisor_id,
                    &claim.fingerprints,
                    machine_id,
                    claim.release_before_revision,
                    now,
                )?;
            }
            SupervisorBotAck {
                claim_revision: Some(revision),
                ..ok
            }
        }
    })
}

/// Answers a bot registry request off the async runtime and sends the ack; `false` ends the
/// socket.
async fn send_supervisor_bot_ack(
    socket: &mut WebSocket,
    state: &RelayState,
    machine_id: &str,
    request: SupervisorBotRequest,
) -> bool {
    let request_id = request.request_id().to_string();
    let bot_state = state.clone();
    let machine = machine_id.to_string();
    let ack = match crate::ipc::run_blocking(move || {
        Ok(bot_state.answer_supervisor_bot(&machine, &request, current_time_secs()))
    })
    .await
    {
        Ok(ack) => ack,
        Err(error) => {
            tracing::warn!(%error, "supervisor bot request failed");
            bot_error_ack(request_id, &BotError::Store(String::new()))
        }
    };
    let Ok(payload) = serde_json::to_string(&ack) else {
        return true;
    };
    matches!(
        timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await,
        Ok(Ok(()))
    )
}

impl RelayState {
    /// Overrides the `FERRYX_RELAY_REQUIRE_E2E` default. Fixtures that exercise the legacy
    /// plaintext relay proxy opt out explicitly with `set_require_e2e(false)`.
    pub fn set_require_e2e(&self, on: bool) {
        self.inner.require_e2e.store(on, Ordering::Relaxed);
    }

    /// Cache a token just issued or revalidated by this machine's gateway.
    pub fn set_account_state(&self, account: Arc<crate::account::service::AccountState>) {
        let previous = {
            let mut guard = self.inner.account_state.lock();
            let prev = guard.take();
            *guard = Some(account.clone());
            prev
        };
        if let Some(prev) = previous {
            if !Arc::ptr_eq(&prev, &account) {
                prev.set_liveness_probe(None);
            }
        }
        let weak_inner = Arc::downgrade(&self.inner);
        account.set_liveness_probe(Some(Arc::new(move |machine_id: &str| {
            let Some(inner) = weak_inner.upgrade() else {
                return false;
            };
            let online = inner
                .control_channels
                .lock()
                .get(machine_id)
                .is_some_and(|ch| !ch.tx.is_closed());
            online
        })));
    }

    pub fn clear_account_state(&self) {
        let previous = self.inner.account_state.lock().take();
        if let Some(prev) = previous {
            prev.set_liveness_probe(None);
        }
    }

    #[cfg(test)]
    pub fn tap_session_traffic(&self, session_id: &str) -> Arc<Mutex<Vec<u8>>> {
        let log = Arc::new(Mutex::new(Vec::new()));
        self.inner
            .spliced_taps
            .lock()
            .insert(session_id.to_string(), Arc::clone(&log));
        log
    }

    pub fn account_state(&self) -> Option<Arc<crate::account::service::AccountState>> {
        self.inner.account_state.lock().clone()
    }

    /// The suspension signal for one session, or a signal that never fires when the session
    /// is already gone.
    fn session_suspension_receiver(&self, session_id: &str) -> watch::Receiver<Option<String>> {
        self.inner
            .pending_sessions
            .lock()
            .get(session_id)
            .map(|entry| entry.suspension.subscribe())
            .unwrap_or_else(|| watch::channel(None).1)
    }

    /// The suspension signal for one control registration, or a signal that never fires when
    /// the registration is gone.
    fn control_suspension_receiver(&self, generation: u64) -> watch::Receiver<Option<String>> {
        self.inner
            .control_suspensions
            .lock()
            .get(&generation)
            .map(|signal| signal.subscribe())
            .unwrap_or_else(|| watch::channel(None).1)
    }

    pub fn register_device_token(&self, machine_id: &str, token: &str) {
        self.inner
            .rejected_device_tokens
            .lock()
            .remove(&(machine_id.to_owned(), token.to_owned()));
        let mut tokens = self.paired_tokens.lock();
        let now = Instant::now();
        tokens.retain(|_, cached| now.duration_since(cached.validated_at) < DEVICE_TOKEN_CACHE_TTL);
        if tokens.len() >= MAX_CACHED_DEVICE_TOKENS
            && !tokens.contains_key(&(machine_id.to_owned(), token.to_owned()))
        {
            if let Some(oldest) = tokens
                .iter()
                .min_by_key(|(_, cached)| cached.validated_at)
                .map(|(key, _)| key.clone())
            {
                tokens.remove(&oldest);
            }
        }
        tokens.insert(
            (machine_id.to_owned(), token.to_owned()),
            CachedDeviceToken { validated_at: now },
        );
    }

    fn has_fresh_device_token(&self, machine_id: &str, token: &str) -> bool {
        let key = (machine_id.to_owned(), token.to_owned());
        let mut tokens = self.paired_tokens.lock();
        let fresh = tokens
            .get(&key)
            .is_some_and(|cached| cached.validated_at.elapsed() < DEVICE_TOKEN_CACHE_TTL);
        if !fresh {
            tokens.remove(&key);
        }
        fresh
    }

    async fn authorize_device_token(
        &self,
        machine_id: &str,
        token: &str,
    ) -> Result<bool, StatusCode> {
        self.check_device_token(machine_id, token)
            .await
            .map(|check| check == DeviceTokenCheck::Authorized)
    }

    /// [`Self::authorize_device_token`] that also says whether a refusal came from the machine
    /// just now or from the relay's negative cache.
    async fn check_device_token(
        &self,
        machine_id: &str,
        token: &str,
    ) -> Result<DeviceTokenCheck, StatusCode> {
        if self.has_fresh_device_token(machine_id, token) {
            return Ok(DeviceTokenCheck::Authorized);
        }
        let key = (machine_id.to_owned(), token.to_owned());
        if self
            .inner
            .rejected_device_tokens
            .lock()
            .get(&key)
            .is_some_and(|rejected_at| rejected_at.elapsed() < REJECTED_DEVICE_TOKEN_TTL)
        {
            return Ok(DeviceTokenCheck::RefusedCached);
        }
        let mut headers = HeaderMap::new();
        let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) else {
            return Ok(DeviceTokenCheck::Refused);
        };
        headers.insert(header::AUTHORIZATION, value);
        let response = proxy_http(
            self,
            machine_id,
            None,
            Method::GET,
            "/api/v1/devices",
            headers,
            Vec::new(),
        )
        .await?;
        if response.status().is_success() {
            self.register_device_token(machine_id, token);
            Ok(DeviceTokenCheck::Authorized)
        } else if response.status() == StatusCode::UNAUTHORIZED
            || response.status() == StatusCode::FORBIDDEN
        {
            let now = Instant::now();
            let mut rejected = self.inner.rejected_device_tokens.lock();
            if rejected.len() >= MAX_REJECTED_DEVICE_TOKENS {
                rejected.retain(|_, at| now.duration_since(*at) < REJECTED_DEVICE_TOKEN_TTL);
            }
            if rejected.len() < MAX_REJECTED_DEVICE_TOKENS {
                rejected.insert(key, now);
            }
            Ok(DeviceTokenCheck::Refused)
        } else {
            Err(response.status())
        }
    }

    fn bind_machine_key(&self, auth: &ControlAuth) -> Result<(), String> {
        let account_record = if let Some(account) = self.account_state() {
            if account.deployment_mode.is_billing_enabled() {
                crate::account::service::try_enrolled_machine_by_id(&account, &auth.machine_id)
                    .map_err(|error| {
                        format!(
                            "ACCOUNT_ENTITLEMENT_UNAVAILABLE: {}: {}",
                            error.code, error.message
                        )
                    })?
            } else {
                crate::account::service::enrolled_machine_by_id(&account, &auth.machine_id)
            }
        } else {
            None
        };
        let account_enrolled = account_record
            .as_ref()
            .is_some_and(|record| record.public_key == auth.public_key);

        if account_enrolled {
            if let Some(account) = self.account_state() {
                if account.deployment_mode.is_billing_enabled() {
                    let record = account_record.as_ref().unwrap();
                    let now = crate::account::billing::routes::billing_now();
                    match crate::account::billing::routes::entitlement_for_user(
                        &account,
                        &record.owner_user_id,
                        now,
                    ) {
                        Ok(entitlement) => {
                            if entitlement.status
                                == crate::account::billing::entitlement::EntitlementStatus::Stopped
                            {
                                return Err("REMOTE_SUSPENDED".into());
                            }
                        }
                        Err(error) => {
                            return Err(format!(
                                "ACCOUNT_ENTITLEMENT_UNAVAILABLE: {}: {}",
                                error.code, error.message
                            ));
                        }
                    }
                }
            }
        }

        self.record_machine_key(auth, account_enrolled)?;
        // Admission is a sighting, including a reconnect of an already-bound key. It runs after
        // `machine_public_keys` is released: it is a disk write.
        if account_enrolled {
            self.touch_account_machine(&auth.machine_id);
            if let (Some(record), Some(device_key)) = (
                account_record
                    .as_ref()
                    .filter(|record| record.device_key.is_none()),
                auth.device_key.as_deref(),
            ) {
                self.backfill_account_machine_device_key(
                    &auth.machine_id,
                    &record.owner_user_id,
                    &auth.public_key,
                    device_key,
                );
            }
        }
        Ok(())
    }

    /// Pins `auth.machine_id` to its public key, in memory and in the relay's key store.
    fn record_machine_key(&self, auth: &ControlAuth, account_enrolled: bool) -> Result<(), String> {
        // Serialize ownership checks and durable enrollment under the same lock.
        let mut keys = self.inner.machine_public_keys.lock();
        if let Some(key) = keys.get(&auth.machine_id) {
            return if key == &auth.public_key {
                Ok(())
            } else {
                Err(MACHINE_ID_CLAIMED.into())
            };
        }
        // A private relay requires an operator-issued enrollment token. An account-enrolled
        // machine on an account-enabled relay satisfies that requirement with the key it
        // enrolled instead, because the account store already pins this machine id to it.
        if !self.inner.machine_tokens.is_empty()
            && !auth
                .enrollment_token
                .as_deref()
                .is_some_and(|token| self.validate_machine_token(token))
            && !account_enrolled
        {
            return Err(ENROLLMENT_TOKEN_REQUIRED.into());
        }
        let mut enrolled = keys.clone();
        if let Some(path) = &self.inner.key_store_path {
            // Another relay process may have enrolled machines since this one loaded the
            // store. Writing our in-memory snapshot would silently drop their records, so
            // re-read and merge under a cross-process transaction lock before persisting.
            // The publication helper uses a separate .lock sidecar; keeping this
            // .tx.lock file open covers both the reload and atomic publication.
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!("Failed to create machine ownership directory: {error}")
                })?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let transaction = options
                .open(path.with_extension("tx.lock"))
                .map_err(|error| {
                    format!("Failed to open machine ownership transaction: {error}")
                })?;
            transaction.lock().map_err(|error| {
                format!("Failed to lock machine ownership transaction: {error}")
            })?;
            #[cfg(test)]
            tests::probe_enrollment_transaction(path, "read");
            match std::fs::read(path) {
                Ok(bytes) => {
                    let on_disk: HashMap<String, String> = serde_json::from_slice(&bytes)
                        .map_err(|error| format!("Corrupt machine ownership store: {error}"))?;
                    for (machine, key) in on_disk {
                        match enrolled.get(&machine) {
                            // A conflicting on-disk owner must not be silently replaced.
                            Some(existing) if existing != &key => {
                                return Err(MACHINE_ID_CLAIMED.into());
                            }
                            Some(_) => {}
                            None => {
                                enrolled.insert(machine, key);
                            }
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Failed to read machine ownership: {error}"));
                }
            }
            // Re-check after merging: the claim may have been taken by another process.
            if enrolled
                .get(&auth.machine_id)
                .is_some_and(|key| key != &auth.public_key)
            {
                return Err(MACHINE_ID_CLAIMED.into());
            }
            enrolled.insert(auth.machine_id.clone(), auth.public_key.clone());
            #[cfg(test)]
            tests::probe_enrollment_transaction(path, "publication");
            write_private_json(path, &enrolled)
                .map_err(|error| format!("Failed to persist machine ownership: {error}"))?;
        } else {
            enrolled.insert(auth.machine_id.clone(), auth.public_key.clone());
        }
        *keys = enrolled;
        Ok(())
    }

    /// Records that an account-enrolled machine is connected now (`last_seen_at`). Blocking.
    /// Never called on close: a fresh `last_seen_at` reads as online for
    /// `MACHINE_ONLINE_FRESHNESS_WINDOW_SECS`, so a close-time touch would show a gone machine
    /// as online.
    fn touch_account_machine(&self, machine_id: &str) {
        let Some(account) = self.account_state() else {
            return;
        };
        let now = crate::account::store::now_secs();
        match crate::account::service::touch_enrolled_machine(&account, machine_id, now) {
            Ok(_) => {}
            Err(error)
                if error.starts_with(crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE) =>
            {
                tracing::debug!(%error, "relay left last_seen_at to the primary on a standby");
            }
            Err(error) => tracing::warn!(%error, "relay could not record machine last_seen_at"),
        }
    }

    /// Backfills `device_key` for an account-enrolled machine whose record predates device keys
    /// (`device_key IS NULL`). Blocking. Never fails control admission if the write fails.
    fn backfill_account_machine_device_key(
        &self,
        machine_id: &str,
        owner_user_id: &str,
        public_key: &str,
        device_key: &str,
    ) {
        let Some(account) = self.account_state() else {
            return;
        };
        match crate::account::service::backfill_enrolled_machine_device_key(
            &account,
            machine_id,
            owner_user_id,
            public_key,
            device_key,
        ) {
            Ok(_) => {}
            Err(error)
                if error.starts_with(crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE) =>
            {
                tracing::debug!(
                    %error,
                    "relay left device_key backfill to the primary on a standby"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "relay could not backfill machine device_key");
            }
        }
    }

    fn machine_touch_interval(&self) -> Duration {
        #[cfg(test)]
        {
            if let Some(interval) = *self.inner.machine_touch_interval.lock() {
                return interval;
            }
        }
        crate::account::service::MACHINE_TOUCH_INTERVAL
    }

    fn admit(&self, ip: IpAddr, now: Instant) -> bool {
        // Expired trackers are pruned by the session sweeper, not on every request: a full
        // scan per admission is O(n) under the global lock.
        let mut admission = self.inner.admission.lock();
        let tracker = admission.entry(ip).or_insert(AttemptTracker {
            started: now,
            attempts: 0,
            failures: 0,
            locked_until: None,
        });
        if tracker.locked_until.is_some_and(|until| now < until) {
            return false;
        }
        if now.duration_since(tracker.started) >= ADMISSION_WINDOW {
            tracker.started = now;
            tracker.attempts = 0;
            tracker.failures = 0;
            tracker.locked_until = None;
        }
        if tracker.attempts >= ADMISSION_ATTEMPTS_PER_WINDOW {
            return false;
        }
        tracker.attempts += 1;
        true
    }

    /// How long until `ip` regains attach admission; zero when it is admitted now.
    fn admission_retry_after(&self, ip: IpAddr, now: Instant) -> Duration {
        let admission = self.inner.admission.lock();
        let Some(tracker) = admission.get(&ip) else {
            return Duration::ZERO;
        };
        let window_ends = tracker.started + ADMISSION_WINDOW;
        tracker
            .locked_until
            .map_or(window_ends, |until| until.max(window_ends))
            .saturating_duration_since(now)
    }

    fn record_auth(&self, ip: IpAddr, success: bool) {
        let mut admission = self.inner.admission.lock();
        if success {
            if let Some(tracker) = admission.get_mut(&ip) {
                tracker.failures = 0;
            }
            return;
        }
        record_failure(&mut admission, ip, Instant::now());
    }

    /// Counts a device token the machine itself refused. A refusal answered from the relay's
    /// negative cache is not counted: the same stale bearer retried by one phone is one
    /// failure, not one per retry.
    fn record_device_token_refusal(&self, ip: IpAddr) {
        let mut trackers = self.inner.device_token_admission.lock();
        record_failure(&mut trackers, ip, Instant::now());
    }

    /// True while `ip` is locked out of the device-token routes by repeated refusals.
    fn device_token_locked_out(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        self.inner
            .device_token_admission
            .lock()
            .get(&ip)
            .is_some_and(|tracker| tracker.locked_until.is_some_and(|until| now < until))
    }

    fn validate_machine_token(&self, token: &str) -> bool {
        if self.inner.machine_tokens.is_empty() {
            // No configured tokens means the relay has nothing to check
            // against; reject explicitly rather than silently accepting
            // anything.
            return false;
        }
        self.inner
            .machine_tokens
            .iter()
            .any(|candidate| candidate == token)
    }

    pub fn register_control_channel(
        &self,
        machine_id: String,
    ) -> (
        u64,
        mpsc::Receiver<IncomingSessionNotice>,
        mpsc::Receiver<GrantDeliveryRequest>,
    ) {
        let (generation, rx, grant_rx, _, _) =
            self.register_control_channel_handle(machine_id, Arc::default());
        (generation, rx, grant_rx)
    }

    /// [`Self::register_control_channel`], also returning the registered channel and grant
    /// sender so the owning socket can bind aliases to exactly its own registration.
    /// `capabilities` is what this control upgrade advertised; it lives and dies with the
    /// generation registered here.
    fn register_control_channel_handle(
        &self,
        machine_id: String,
        capabilities: Arc<[String]>,
    ) -> ControlRegistration {
        self.register_control_channel_if(machine_id, capabilities, |_| true)
            .expect("an unconditional control registration is always admitted")
    }

    /// [`Self::register_control_channel_handle`] that first asks `admit`, under the registry
    /// lock, whether this registration may replace what is there; `None` when it may not.
    fn register_control_channel_if(
        &self,
        machine_id: String,
        capabilities: Arc<[String]>,
        admit: impl FnOnce(&HashMap<String, ControlChannel>) -> bool,
    ) -> Option<ControlRegistration> {
        let (tx, rx) = mpsc::channel(MAX_PENDING_SESSIONS);
        let (grant_tx, grant_rx) = mpsc::channel(1);
        let channel = {
            // One lock order everywhere: `control_channels` before `grant_channels`.
            let mut channels = self.inner.control_channels.lock();
            if !admit(&channels) {
                return None;
            }
            let mut grants = self.inner.grant_channels.lock();
            let channel = ControlChannel {
                generation: self.inner.next_generation.fetch_add(1, Ordering::Relaxed),
                tx,
                capabilities,
            };
            channels.insert(machine_id.clone(), channel.clone());
            grants.insert(machine_id, grant_tx.clone());
            channel
        };
        let generation = channel.generation;
        self.inner
            .control_suspensions
            .lock()
            .insert(generation, new_suspension_signal());
        Some((generation, rx, grant_rx, channel, grant_tx))
    }

    fn unregister_control_channel(&self, _machine_token: &str, generation: u64) {
        let mut channels = self.inner.control_channels.lock();
        let mut grants = self.inner.grant_channels.lock();
        let retired: Vec<String> = channels
            .iter()
            .filter(|(_, channel)| channel.generation == generation)
            .map(|(machine, _)| machine.clone())
            .collect();
        channels.retain(|_, channel| channel.generation != generation);
        let mut pool = self.inner.data_pool.lock();
        for machine in retired {
            grants.remove(&machine);
            if let Some(idle) = pool.get_mut(&machine) {
                idle.retain(|entry| entry.control_generation != generation);
            }
        }
        drop(pool);
        drop(grants);
        drop(channels);
        self.inner.control_suspensions.lock().remove(&generation);
        #[cfg(test)]
        self.inner
            .control_unregistrations
            .send_modify(|count| *count += 1);
    }

    /// Takes an idle data channel still backed by the machine's live control
    /// generation (and the caller's expected one, when given).
    fn take_pooled_data(
        &self,
        machine: &str,
        expected_generation: Option<u64>,
    ) -> Option<(WebSocket, u64)> {
        let live = self.inner.control_channels.lock().get(machine)?.generation;
        if expected_generation.is_some_and(|expected| expected != live) {
            return None;
        }
        let mut pool = self.inner.data_pool.lock();
        let idle = pool.get_mut(machine)?;
        while let Some(entry) = idle.pop() {
            if entry.control_generation == live && entry.idle_since.elapsed() < DATA_POOL_IDLE {
                return Some((entry.socket, live));
            }
        }
        None
    }

    fn return_pooled_data(&self, machine: &str, control_generation: u64, socket: WebSocket) {
        let channels = self.inner.control_channels.lock();
        if channels.get(machine).map(|channel| channel.generation) != Some(control_generation) {
            return;
        }
        let mut pool = self.inner.data_pool.lock();
        let idle = pool.entry(machine.to_owned()).or_default();
        if idle.len() < DATA_POOL_PER_MACHINE {
            idle.push(PooledDataSocket {
                socket,
                control_generation,
                idle_since: Instant::now(),
            });
        }
    }

    /// Hands one sealed grant to a machine's live control socket and waits for the
    /// daemon's acknowledgement. The envelope is already sealed to the daemon's attach
    /// key, so the relay carries ciphertext and never a plaintext pairing token. The account's
    /// `account_signature` travels with it, so the machine need not trust the relay for it.
    pub async fn deliver_grant_offer(
        &self,
        machine_id: &str,
        envelope: crate::remote::account_protocol::AccountGrantOfferEnvelope,
        account_signature: Option<String>,
    ) -> Result<AccountGrantOfferDelivered, StatusCode> {
        let sender = {
            let channels = self.inner.grant_channels.lock();
            channels.get(machine_id).cloned()
        }
        .ok_or(StatusCode::NOT_FOUND)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        let delivery = AccountGrantOfferDelivery {
            machine_id: machine_id.to_owned(),
            envelope,
            account_signature,
        };
        sender
            .try_send(GrantDeliveryRequest {
                delivery,
                ack: ack_tx,
            })
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        match timeout(GRANT_DELIVERY_TIMEOUT, ack_rx).await {
            Ok(Ok(delivered)) => Ok(delivered),
            Ok(Err(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
            Err(_) => Err(StatusCode::GATEWAY_TIMEOUT),
        }
    }

    /// Test shorthand for [`Self::bind_control_alias_for`] that binds whatever channel is
    /// currently registered under `machine_token`.
    #[cfg(test)]
    pub fn bind_control_alias(&self, machine_token: &str, alias: String) -> bool {
        let channel = self
            .inner
            .control_channels
            .lock()
            .get(machine_token)
            .cloned();
        let grant = self.inner.grant_channels.lock().get(machine_token).cloned();
        match (channel, grant) {
            (Some(channel), Some(grant)) => self.bind_control_alias_for(&channel, &grant, alias),
            _ => false,
        }
    }

    /// Makes the caller's own control registration (`channel`, `grant`) reachable as `alias`
    /// (the machine id a token-authenticated daemon announces): session allocation and grant
    /// delivery both look the machine up by that id, so both maps get the alias.
    /// Unregistering the generation retires every name it was bound to.
    ///
    /// The alias is bound to the caller's generation, never to whatever currently sits under
    /// a shared token, and it is refused when another live control generation already holds
    /// it or when an Ed25519 identity has enrolled that machine id: a token-authenticated
    /// daemon must not take over another machine's routing.
    fn bind_control_alias_for(
        &self,
        channel: &ControlChannel,
        grant: &mpsc::Sender<GrantDeliveryRequest>,
        alias: String,
    ) -> bool {
        if self.inner.machine_public_keys.lock().contains_key(&alias) {
            return false;
        }
        // One lock order everywhere: `control_channels` before `grant_channels`.
        let mut channels = self.inner.control_channels.lock();
        let mut grants = self.inner.grant_channels.lock();
        if channels.get(&alias).is_some_and(|existing| {
            existing.generation != channel.generation && !existing.tx.is_closed()
        }) {
            return false;
        }
        grants.insert(alias.clone(), grant.clone());
        channels.insert(alias, channel.clone());
        true
    }

    /// Trusted in-process issuance API. The caller must supply an opaque,
    /// unpredictable ID and a machine identity with a live control channel.
    /// Registry insertion and notification are atomic with respect to admission.
    pub fn notify_incoming_session(&self, machine_token: &str, session_id: &str) -> bool {
        self.issue_session(machine_token, session_id, None, false)
    }

    pub fn issue_session(
        &self,
        machine_token: &str,
        session_id: &str,
        generation: Option<u64>,
        opaque: bool,
    ) -> bool {
        self.issue_session_of_kind(
            machine_token,
            session_id,
            generation,
            opaque,
            SessionKind::Http,
        )
    }

    /// [`Self::issue_session`] for a declared [`SessionKind`]. The kind is recorded in the same
    /// registry insertion the daemon's notice races against, so either half sees it. A plain
    /// session is parsed by the relay and always keeps the default kind.
    pub fn issue_session_of_kind(
        &self,
        machine_token: &str,
        session_id: &str,
        generation: Option<u64>,
        opaque: bool,
        session_kind: SessionKind,
    ) -> bool {
        self.try_issue_session_of_kind(machine_token, session_id, generation, opaque, session_kind)
            .is_ok()
    }

    /// [`Self::issue_session_of_kind`] with the reason a session was refused.
    pub fn try_issue_session_of_kind(
        &self,
        machine_token: &str,
        session_id: &str,
        generation: Option<u64>,
        opaque: bool,
        session_kind: SessionKind,
    ) -> Result<(), IssueRejection> {
        let channels = self.inner.control_channels.lock();
        let Some(channel) = channels.get(machine_token) else {
            return Err(IssueRejection::Offline);
        };
        if generation.is_some_and(|id| id != channel.generation) {
            return Err(IssueRejection::StaleGeneration);
        }
        let mut sessions = self.inner.pending_sessions.lock();
        if pending_budget_exhausted(&sessions, machine_token) || sessions.contains_key(session_id) {
            return Err(IssueRejection::Busy);
        }
        match channel.tx.try_send(IncomingSessionNotice {
            session_id: session_id.into(),
            opaque,
            ws_bridge: false,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return Err(IssueRejection::Busy),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(IssueRejection::Offline),
        }
        sessions.insert(
            session_id.into(),
            WaitingHalf {
                generation: self.inner.next_generation.fetch_add(1, Ordering::Relaxed),
                owner: machine_token.to_owned(),
                control_generation: channel.generation,
                created_at: Instant::now(),
                kind: None,
                opaque,
                session_kind: if opaque {
                    session_kind
                } else {
                    SessionKind::Http
                },
                notify: None,
                active: false,
                suspension: new_suspension_signal(),
                data_max_message: MAX_MESSAGE_SIZE,
            },
        );
        Ok(())
    }

    /// True when the machine's live control generation advertised `capability`. A reconnect
    /// replaces the channel, so nothing advertised by an earlier generation survives it.
    fn machine_supports(&self, machine: &str, capability: &str) -> bool {
        self.inner
            .control_channels
            .lock()
            .get(machine)
            .is_some_and(|channel| channel.supports(capability))
    }

    /// The largest message the data half of `session_id` may send; the default for an unknown
    /// session.
    fn session_data_max_message(&self, session_id: &str) -> usize {
        self.inner
            .pending_sessions
            .lock()
            .get(session_id)
            .map_or(MAX_MESSAGE_SIZE, |waiting| waiting.data_max_message)
    }

    /// The lifetime a splice of `session_id` gets; the default for an unknown session.
    fn session_lifetime(&self, session_id: &str) -> Duration {
        self.inner
            .pending_sessions
            .lock()
            .get(session_id)
            .map_or(SessionKind::Http, |waiting| waiting.session_kind)
            .lifetime()
    }

    /// Reserve before upgrade so concurrent duplicates receive HTTP 409.
    fn reserve_half(
        &self,
        session_id: &str,
        kind: HalfKind,
    ) -> Result<(u64, PairingOutcome), StatusCode> {
        // Lock order matches allocate_session (control_channels before
        // pending_sessions) so the two paths cannot deadlock against each other.
        let channels = self.inner.control_channels.lock();
        let mut sessions = self.inner.pending_sessions.lock();
        let waiting = sessions.get_mut(session_id).ok_or(StatusCode::NOT_FOUND)?;
        // An allocation for the encrypted path is only ever taken by the opaque route, and a
        // plain allocation is never taken by it: the two carry different traffic and must not
        // be interchangeable.
        match kind {
            HalfKind::Opaque if !waiting.opaque => return Err(StatusCode::NOT_FOUND),
            HalfKind::Client if waiting.opaque => return Err(StatusCode::NOT_FOUND),
            _ => {}
        }
        if waiting.active || waiting.kind == Some(kind) {
            return Err(StatusCode::CONFLICT);
        }
        if waiting.created_at.elapsed() >= SESSION_PAIRING_TIMEOUT {
            return Err(StatusCode::GONE);
        }
        // The authorization that created this session belongs to one control
        // generation. If the owner has since reconnected (new generation) or gone
        // away, the session is no longer backed by a live authorization.
        if channels
            .get(&waiting.owner)
            .map(|channel| channel.generation)
            != Some(waiting.control_generation)
        {
            return Err(StatusCode::GONE);
        }
        let outcome = if let Some(tx) = waiting.notify.take() {
            waiting.active = true;
            PairingOutcome::HandOff(tx)
        } else {
            let (tx, rx) = oneshot::channel();
            waiting.kind = Some(kind);
            waiting.notify = Some(tx);
            PairingOutcome::Waiting { rx }
        };
        Ok((waiting.generation, outcome))
    }

    fn remove_pending(&self, session_id: &str, generation: u64) {
        let mut sessions = self.inner.pending_sessions.lock();
        if sessions
            .get(session_id)
            .is_some_and(|entry| entry.generation == generation)
        {
            sessions.remove(session_id);
        }
    }

    /// Sweeps the pending-session registry, dropping any entry that has
    /// been waiting longer than [`SESSION_PAIRING_TIMEOUT`]. Dropping the
    /// entry drops its `notify` sender, which causes the waiting task's
    /// `rx.await` to resolve to an error so it can close its socket.
    fn sweep_expired_sessions(&self) {
        let now = Instant::now();
        let now_secs = current_time_secs();
        self.inner
            .pending_socket_tickets
            .lock()
            .retain(|_, (_, _, _, expiry)| *expiry > now_secs);
        self.paired_tokens
            .lock()
            .retain(|_, cached| now.duration_since(cached.validated_at) < DEVICE_TOKEN_CACHE_TTL);
        self.inner
            .rejected_device_tokens
            .lock()
            .retain(|_, at| now.duration_since(*at) < REJECTED_DEVICE_TOKEN_TTL);
        self.inner
            .pairings
            .lock()
            .retain(|_, p| p.registration.expires_at > now_secs);
        let live = |tracker: &AttemptTracker| {
            now.duration_since(tracker.started) < ADMISSION_WINDOW
                || tracker.locked_until.is_some_and(|until| now < until)
        };
        self.inner
            .admission
            .lock()
            .retain(|_, tracker| live(tracker));
        self.inner
            .pairing_admission
            .lock()
            .retain(|_, tracker| live(tracker));
        self.inner
            .device_token_admission
            .lock()
            .retain(|_, tracker| live(tracker));
        let mut sessions = self.inner.pending_sessions.lock();
        sessions.retain(|_, waiting| {
            waiting.active || waiting.created_at.elapsed() < SESSION_PAIRING_TIMEOUT
        });
        drop(sessions);
        let mut pool = self.inner.data_pool.lock();
        pool.retain(|_, idle| {
            idle.retain(|entry| entry.idle_since.elapsed() < DATA_POOL_IDLE);
            !idle.is_empty()
        });
    }
}

impl RelayState {
    fn register_pairing(
        &self,
        machine: &str,
        generation: u64,
        mut registration: RegisterPairingPin,
    ) -> Result<(), &'static str> {
        let channels = self.inner.control_channels.lock();
        let now = current_time_secs();
        if channels
            .get(machine)
            .is_none_or(|c| c.generation != generation)
            || registration.machine_id != machine
            || registration.pin.len() != 6
            || !registration.pin.bytes().all(|b| b.is_ascii_digit())
            || !(16..=64).contains(&registration.pairing_token.len())
            || !registration
                .pairing_token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || registration.expires_at <= now
            || registration.expires_at > now + MAX_PAIRING_LEASE + PAIRING_CLOCK_SKEW_TOLERANCE
        {
            return Err("Invalid pairing registration");
        }
        // The daemon computes the expiry on its own clock; the relay's clock is the one
        // that enforces the lease.
        registration.expires_at = registration.expires_at.min(now + MAX_PAIRING_LEASE);
        let mut pairings = self.inner.pairings.lock();
        pairings.retain(|_, p| p.registration.expires_at > current_time_secs());
        // A daemon that retries after a lost ACK re-sends the identical registration.
        // Treat that as already-satisfied instead of an error, without consuming another
        // slot against MAX_ACTIVE_PAIRING_PINS_PER_MACHINE and without refreshing the
        // lease (which would let a caller keep one short code alive indefinitely).
        if let Some(existing) = pairings.get(&registration.pin) {
            // Idempotency must not resurrect a record owned by a superseded control
            // generation: the retry has to come from the same owner AND the same live
            // control generation, not merely reuse the machine id and token.
            let same_request = existing.registration.machine_id == registration.machine_id
                && existing.registration.pairing_token == registration.pairing_token
                && existing.control_generation == generation;
            return if same_request {
                Ok(())
            } else {
                Err("Pairing code already registered")
            };
        }
        if pairings
            .values()
            .any(|p| p.registration.pairing_token == registration.pairing_token)
        {
            return Err("Pairing code already registered");
        }
        if pairings
            .values()
            .filter(|p| p.registration.machine_id == machine)
            .count()
            >= MAX_ACTIVE_PAIRING_PINS_PER_MACHINE
        {
            return Err("Maximum active pairing codes exceeded");
        }
        pairings.insert(
            registration.pin.clone(),
            RegisteredPairing {
                registration,
                control_generation: generation,
                state: PairingState::Ready,
                claim_fence: 0,
                claim_expires_at: None,
            },
        );
        Ok(())
    }

    fn consume_pairing(&self, pin: &str, token: &str, control_generation: u64, claim_fence: u64) {
        let mut pairings = self.inner.pairings.lock();
        if let Some(p) = pairings.get_mut(pin) {
            if p.state == PairingState::Claimed
                && p.registration.pairing_token == token
                && p.control_generation == control_generation
                && p.claim_fence == claim_fence
            {
                p.claim_expires_at = None;
                p.state = PairingState::Consumed;
            }
        }
    }

    fn rollback_pairing(&self, pin: &str, token: &str, control_generation: u64, claim_fence: u64) {
        let mut pairings = self.inner.pairings.lock();
        if let Some(p) = pairings.get_mut(pin) {
            if p.state == PairingState::Claimed
                && p.registration.pairing_token == token
                && p.control_generation == control_generation
                && p.claim_fence == claim_fence
            {
                p.claim_expires_at = None;
                if p.registration.expires_at > current_time_secs() {
                    p.state = PairingState::Ready;
                } else {
                    p.state = PairingState::Expired;
                }
            }
        }
    }

    fn claim_pairing(
        &self,
        ip: IpAddr,
        payload: &PublicPairExchangeRequest,
        machine: Option<&str>,
    ) -> Result<PairingClaimGuard, StatusCode> {
        let now = Instant::now();
        // Expired trackers are pruned by the session sweeper; a stale one is reset here.
        let mut admission = self.inner.pairing_admission.lock();
        let tracker = admission.entry(ip).or_insert(AttemptTracker {
            started: now,
            attempts: 0,
            failures: 0,
            locked_until: None,
        });
        if tracker.locked_until.is_some_and(|until| now < until) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if now.duration_since(tracker.started) >= ADMISSION_WINDOW {
            *tracker = AttemptTracker {
                started: now,
                attempts: 0,
                failures: 0,
                locked_until: None,
            };
        }
        // Snapshot live control generations first. register_pairing takes
        // control_channels before pairings, so acquiring them in that same order here
        // keeps the two paths deadlock-free.
        let live_generations: HashMap<String, u64> = self
            .inner
            .control_channels
            .lock()
            .iter()
            .map(|(machine, channel)| (machine.clone(), channel.generation))
            .collect();
        let mut pairings = self.inner.pairings.lock();
        let pairing = pairings.values_mut().find(|p| {
            if let Some(token) = &payload.pairing_token {
                &p.registration.pairing_token == token
            } else {
                payload.pin.as_ref().map_or_else(
                    || {
                        payload.code.as_ref().is_some_and(|code| {
                            code == &p.registration.pin || code == &p.registration.pairing_token
                        })
                    },
                    |pin| pin == &p.registration.pin,
                )
            }
        });
        if let Some(p) = pairing {
            // The credentials handed back are attributed to the registering machine, so
            // that machine must still be the live control identity for the generation it
            // registered under. Otherwise a code registered by an earlier (or departed)
            // control channel could still mint credentials for that identity.
            // Compare the relay's own stamped generation - never the client-supplied
            // attempt counter, and with no optional-field bypass.
            let control_identity_is_live = live_generations
                .get(&p.registration.machine_id)
                .is_some_and(|current| *current == p.control_generation);
            let is_claim_available = match p.state {
                PairingState::Ready => true,
                PairingState::Claimed => p
                    .claim_expires_at
                    .is_some_and(|expires_at| now >= expires_at),
                _ => false,
            };
            if is_claim_available
                && p.registration.expires_at > current_time_secs()
                && machine.is_none_or(|m| m == p.registration.machine_id)
                && control_identity_is_live
            {
                let claim_fence = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
                p.state = PairingState::Claimed;
                p.claim_fence = claim_fence;
                p.claim_expires_at = Some(now + PAIRING_CLAIM_LEASE_DURATION);
                // A caller can register its own known PINs. A match must not
                // replenish its guessing budget before daemon authentication.
                // The validated control generation travels with the claim so dispatch
                // can refuse a channel that was replaced after this check.
                return Ok(PairingClaimGuard {
                    armed: true,
                    state: self.clone(),
                    machine_id: p.registration.machine_id.clone(),
                    pin: p.registration.pin.clone(),
                    pairing_token: p.registration.pairing_token.clone(),
                    control_generation: p.control_generation,
                    claim_fence,
                });
            }
        }
        tracker.failures += 1;
        if tracker.failures >= 5 {
            tracker.locked_until = Some(now + ADMISSION_WINDOW);
        }
        Err(StatusCode::NOT_FOUND)
    }

    /// How long `ip` stays locked out of pairing claims.
    fn pairing_retry_after(&self, ip: IpAddr) -> Duration {
        let now = Instant::now();
        self.inner
            .pairing_admission
            .lock()
            .get(&ip)
            .and_then(|tracker| tracker.locked_until)
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    /// Reserve the relay's HTTP half before notifying the daemon, so even an
    /// immediate data connection hands its socket directly to this request. Also returns
    /// the control generation the channel was issued under so it can be pooled against that
    /// fence.
    async fn open_session_channel_at(
        &self,
        machine: &str,
        expected_generation: Option<u64>,
    ) -> Result<(WebSocket, SessionGuard, u64), StatusCode> {
        self.open_session_channel_with(machine, expected_generation, false)
            .await
            .map(|(socket, guard, control_generation, _)| (socket, guard, control_generation))
    }

    /// Like [`Self::open_session_channel_at`]. With `ws_bridge` the session is offered as a
    /// ws-bridge session, but only when the very control generation the notice goes to
    /// advertised [`DAEMON_WS_BRIDGE_BATCHED_CAPABILITY`]; the returned flag says which kind the
    /// daemon was told to serve.
    async fn open_session_channel_with(
        &self,
        machine: &str,
        expected_generation: Option<u64>,
        requested_ws_bridge: bool,
    ) -> Result<(WebSocket, SessionGuard, u64, bool), StatusCode> {
        // The relay's own proxied channel is plaintext by construction: this is the legacy
        // `/host/...` path, where the relay itself speaks HTTP to the machine. Encrypted
        // sessions are only issued to clients through `attach_session_handler` (`?e2e=1`),
        // because the relay holds no attach key and cannot run the Noise handshake itself.
        let session_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let generation = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
        let guard = SessionGuard {
            armed: true,
            state: self.clone(),
            session_id: session_id.clone(),
            generation,
        };
        let control_generation;
        let ws_bridge;
        {
            let channels = self.inner.control_channels.lock();
            let channel = channels.get(machine).ok_or(StatusCode::NOT_FOUND)?;
            // A claim authorized against one control generation must not be dispatched
            // to a replacement channel that never held that authorization.
            if expected_generation.is_some_and(|expected| expected != channel.generation) {
                return Err(StatusCode::GONE);
            }
            control_generation = channel.generation;
            ws_bridge =
                requested_ws_bridge && channel.supports(DAEMON_WS_BRIDGE_BATCHED_CAPABILITY);
            let mut sessions = self.inner.pending_sessions.lock();
            if pending_budget_exhausted(&sessions, machine) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            sessions.insert(
                session_id.clone(),
                WaitingHalf {
                    generation,
                    owner: machine.to_owned(),
                    control_generation: channel.generation,
                    created_at: Instant::now(),
                    kind: Some(HalfKind::Client),
                    notify: Some(tx),
                    active: false,
                    opaque: false,
                    session_kind: SessionKind::Http,
                    suspension: new_suspension_signal(),
                    data_max_message: if ws_bridge {
                        WS_BRIDGE_DATA_MAX_MESSAGE
                    } else {
                        MAX_MESSAGE_SIZE
                    },
                },
            );
            channel
                .tx
                .try_send(IncomingSessionNotice {
                    session_id,
                    opaque: false,
                    ws_bridge,
                })
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        let socket = match timeout(SESSION_PAIRING_TIMEOUT, rx).await {
            Ok(Ok(socket)) => socket,
            // The sweeper retires an unpaired entry at the same deadline this wait uses, so a
            // dropped sender is the same pairing timeout, reported with its stage.
            Err(_) | Ok(Err(_)) => return Err(StatusCode::GATEWAY_TIMEOUT),
        };
        Ok((socket, guard, control_generation, ws_bridge))
    }
}

const SOCKET_TICKET_TTL: u64 = 30;
/// Outstanding socket tickets one machine may hold; the relay-wide bound is
/// `MAX_PENDING_SESSIONS`.
const MAX_SOCKET_TICKETS_PER_MACHINE: usize = MAX_PENDING_SESSIONS_PER_MACHINE;
const MAX_ACTIVE_PAIRING_PINS_PER_MACHINE: usize = 5;
/// Upper bound on how long a registering daemon may keep a 6-digit pairing code live.
/// A short numeric code is only safe as a brief lease, so the relay caps the lifetime
/// rather than trusting the client-supplied `expires_at`.
const MAX_PAIRING_LEASE: u64 = 600;
/// How far a registering daemon's clock may run ahead of the relay's. A full-lease
/// request from a slightly fast daemon is clamped to the cap instead of refused.
const PAIRING_CLOCK_SKEW_TOLERANCE: u64 = 30;

/// The bearer a device presents, trimmed. Every device-token route parses it the same way,
/// so a token that works over HTTP also works for a socket ticket.
fn device_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

async fn socket_ticket_handler(
    State(state): State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(mut body): Json<serde_json::Value>,
) -> Result<Response, StatusCode> {
    let ip = peer_ip(peer);
    if let Err(refusal) = plaintext_gate(&state, &headers, &machine, "/api/v1/socket-ticket") {
        return Ok(refusal);
    }
    let device_token = device_bearer(&headers)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    // The public route supplies machineId; the shared wire type also supports
    // callers that include it explicitly, but must not permit a conflicting ID.
    let object = body.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?;
    object
        .entry("machineId")
        .or_insert_with(|| machine.clone().into());
    let request: SocketTicketRequest =
        serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if request.machine_id != machine || !valid_socket_target(&request.target) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if state
        .inner
        .control_channels
        .lock()
        .get(&machine)
        .is_none_or(|c| c.tx.is_closed())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    // A locked-out address is refused before its bearer is probed against the host.
    if state.device_token_locked_out(ip) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    match state.check_device_token(&machine, &device_token).await {
        Ok(DeviceTokenCheck::Authorized) => {}
        Ok(refusal @ (DeviceTokenCheck::Refused | DeviceTokenCheck::RefusedCached)) => {
            if refusal == DeviceTokenCheck::Refused {
                state.record_device_token_refusal(ip);
            }
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": "Device token not authorized for this machine"
                })),
            )
                .into_response());
        }
        // The same contract host_http_handler and attach answer for an unconfirmed token.
        Err(status) => return Ok(device_token_unconfirmed(status)),
    }
    // A stopped owner gets no new terminal or events socket, as on the HTTP route.
    if let Some(account) = state
        .account_state()
        .filter(|account| account.deployment_mode.is_billing_enabled())
    {
        if let Err(error) = enrolled_owner_entitlement_gate(account, machine.clone()).await {
            return Ok(error.into_response());
        }
    }
    let now = current_time_secs();
    let mut tickets = state.inner.pending_socket_tickets.lock();
    tickets.retain(|_, (_, _, _, expiry)| *expiry > now);
    let owned = tickets
        .values()
        .filter(|(owner, _, _, _)| *owner == machine)
        .count();
    // One machine's device holders may not take every ticket slot on the relay.
    if tickets.len() >= MAX_PENDING_SESSIONS || owned >= MAX_SOCKET_TICKETS_PER_MACHINE {
        return Ok(crate::account::service::ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "RELAY_BUSY",
            "the relay has too many sockets waiting for this machine; retry shortly",
        )
        .into_response());
    }
    let ticket = uuid::Uuid::new_v4().to_string();
    let expires_at = now + SOCKET_TICKET_TTL;
    tickets.insert(
        ticket.clone(),
        (machine, request.target, device_token, expires_at),
    );
    Ok(Json(SocketTicketResponse { ticket, expires_at }).into_response())
}

pub(crate) fn valid_socket_target(target: &str) -> bool {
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
        || target == crate::remote::dag_api::DAG_SOCKET_TARGET
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SocketQuery {
    ticket: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DagSocketQuery {
    ticket: String,
    workspace_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSocketQuery {
    pub ticket: String,
    pub render: Option<String>,
    #[serde(default, deserialize_with = "canonical_socket_dimension")]
    pub cols: Option<u16>,
    #[serde(default, deserialize_with = "canonical_socket_dimension")]
    pub rows: Option<u16>,
    #[serde(rename = "daemonEpoch")]
    pub daemon_epoch: Option<crate::scoped_contracts::Epoch>,
    #[serde(rename = "afterSequence")]
    pub after_sequence: Option<crate::scoped_contracts::Epoch>,
    /// `1` asks the host for sequenced input (`inputAckV1`); a host without it ignores the key.
    #[serde(rename = "inputAck")]
    pub input_ack: Option<String>,
}

fn canonical_socket_dimension<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u16>, D::Error> {
    let value = String::deserialize(deserializer)?;
    let number: u16 = value.parse().map_err(serde::de::Error::custom)?;
    if number.to_string() != value {
        return Err(serde::de::Error::custom("noncanonical socket dimension"));
    }
    Ok(Some(number))
}

/// Status for a socket query the handler could not parse. A missing ticket or a key that
/// carries a credential is an authorization failure (401); anything else is a malformed
/// request (400), so a client bug in a resize parameter never reads as a revoked device.
fn socket_query_rejection(raw: Option<&str>) -> StatusCode {
    let mut ticket = false;
    for (key, _) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        let key = key.to_ascii_lowercase();
        if matches!(key.as_str(), "token" | "access_token" | "authorization") {
            return StatusCode::UNAUTHORIZED;
        }
        ticket |= key == "ticket";
    }
    if ticket {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::UNAUTHORIZED
    }
}

fn consume_socket_ticket(
    state: &RelayState,
    query: Result<Query<SocketQuery>, axum::extract::rejection::QueryRejection>,
    raw_query: Option<&str>,
    machine: &str,
    target: &str,
) -> Result<String, StatusCode> {
    // Unknown query keys (including token/access_token/authorization) are
    // forbidden, even when accompanied by a valid one-time ticket.
    let Query(query) = query.map_err(|_| socket_query_rejection(raw_query))?;
    let ticket = query.ticket.ok_or(StatusCode::UNAUTHORIZED)?;
    let (issued_machine, issued_target, device_token, expiry) = state
        .inner
        .pending_socket_tickets
        .lock()
        .remove(&ticket)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if issued_machine != machine || issued_target != target || expiry <= current_time_secs() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(device_token)
}

async fn browser_events_handler(
    State(state): State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    query: Result<Query<SocketQuery>, axum::extract::rejection::QueryRejection>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let target = "/api/v1/events";
    if let Err(refusal) = plaintext_gate(&state, &headers, &machine, target) {
        return Ok(refusal);
    }
    let device_token =
        consume_socket_ticket(&state, query, raw_query.as_deref(), &machine, target)?;
    browser_socket(state, machine, target.into(), device_token, ws).await
}

async fn browser_screencast_handler(
    State(state): State<RelayState>,
    AxumPath((machine, browser_id)): AxumPath<(String, String)>,
    query: Result<Query<SocketQuery>, axum::extract::rejection::QueryRejection>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if let Err(refusal) = plaintext_gate(&state, &headers, &machine, "/api/v1/browser") {
        return Ok(refusal);
    }
    let target = format!("/api/v1/browser/{browser_id}");
    if !valid_socket_target(&target) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let device_token =
        consume_socket_ticket(&state, query, raw_query.as_deref(), &machine, &target)?;
    browser_socket(state, machine, target, device_token, ws).await
}

/// Forwards one authenticated DAG stream to the host. The tunnel bridge is the
/// same one terminal and event sockets already use; only the target differs.
async fn dag_stream_handler(
    State(state): State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    query: Result<Query<DagSocketQuery>, axum::extract::rejection::QueryRejection>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if let Err(refusal) = plaintext_gate(
        &state,
        &headers,
        &machine,
        crate::remote::dag_api::DAG_SOCKET_TARGET,
    ) {
        return Ok(refusal);
    }
    let Query(query) = query.map_err(|_| socket_query_rejection(raw_query.as_deref()))?;
    if query.workspace_id.is_empty()
        || query.workspace_id.len() > 256
        || !query
            .workspace_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':'))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let base = crate::remote::dag_api::DAG_SOCKET_TARGET;
    let device_token = consume_socket_ticket(
        &state,
        Ok(Query(SocketQuery {
            ticket: Some(query.ticket),
        })),
        None,
        &machine,
        base,
    )?;
    let target = format!("{base}?workspaceId={}", query.workspace_id);
    browser_socket(state, machine, target, device_token, ws).await
}

async fn browser_terminal_handler(
    State(state): State<RelayState>,
    AxumPath((machine, terminal)): AxumPath<(String, String)>,
    query: Result<Query<TerminalSocketQuery>, axum::extract::rejection::QueryRejection>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if let Err(refusal) = plaintext_gate(&state, &headers, &machine, "/api/v1/terminal") {
        return Ok(refusal);
    }
    let Query(query) = query.map_err(|_| socket_query_rejection(raw_query.as_deref()))?;
    let target = format!("/api/v1/terminal/{terminal}");
    let control = |value: &Option<String>| {
        value
            .as_ref()
            .is_some_and(|value| value.chars().any(char::is_control))
    };
    if !valid_socket_target(&target) || control(&query.render) || control(&query.input_ack) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let device_token = consume_socket_ticket(
        &state,
        Ok(Query(SocketQuery {
            ticket: Some(query.ticket),
        })),
        None,
        &machine,
        &target,
    )?;
    let mut uri = reqwest::Url::parse(&format!("ws://localhost{target}"))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if query.render.is_some()
        || query.cols.is_some()
        || query.rows.is_some()
        || query.daemon_epoch.is_some()
        || query.after_sequence.is_some()
        || query.input_ack.is_some()
    {
        let mut params = uri.query_pairs_mut();
        if let Some(render) = query.render {
            params.append_pair("render", &render);
        }
        if let Some(cols) = query.cols {
            params.append_pair("cols", &cols.to_string());
        }
        if let Some(rows) = query.rows {
            params.append_pair("rows", &rows.to_string());
        }
        if let Some(epoch) = query.daemon_epoch {
            params.append_pair("daemonEpoch", &epoch.0.to_string());
        }
        if let Some(sequence) = query.after_sequence {
            params.append_pair("afterSequence", &sequence.0.to_string());
        }
        if let Some(input_ack) = query.input_ack {
            params.append_pair("inputAck", &input_ack);
        }
    }
    let target = match uri.query() {
        Some(query) => format!("{}?{query}", uri.path()),
        None => uri.path().to_owned(),
    };
    browser_socket(state, machine, target, device_token, ws).await
}

const BROWSER_MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;
/// Read buffer for one browser bridge's tunnel side.
const BRIDGE_READ_BUFFER: usize = 64 * 1024;

async fn browser_socket(
    state: RelayState,
    machine: String,
    target: String,
    device_token: String,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let is_browser = target.starts_with("/api/v1/browser/");
    let max_size = if is_browser {
        BROWSER_MAX_MESSAGE_SIZE
    } else {
        MAX_MESSAGE_SIZE
    };
    // `wsBridgeV1` alone is a daemon whose bridge flushes every message (v2026.1216.1); spliced,
    // it costs more daemon CPU than the duplex bridge, so only the batched bridge is spliced.
    let splice = ws_splice_enabled()
        && state.machine_supports(&machine, DAEMON_WS_BRIDGE_BATCHED_CAPABILITY);
    let (data, guard, _, ws_bridge) = state
        .open_session_channel_with(&machine, None, splice)
        .await?;
    tracing::debug!(ws_bridge, "relay browser bridge opened");
    let session_id = guard.session_id.clone();
    let mut suspension = state.session_suspension_receiver(&session_id);
    #[cfg(test)]
    if !ws_bridge {
        state.inner.duplex_bridges.fetch_add(1, Ordering::Relaxed);
    }
    Ok(ws
        .max_message_size(max_size)
        .max_frame_size(max_size)
        .read_buffer_size(SESSION_READ_BUFFER)
        .on_upgrade(move |browser| async move {
            // The bridge ends itself at the deadline with a close frame; the outer bound only
            // backstops that best-effort close.
            let deadline = tokio::time::Instant::now() + SESSION_TRANSFER_TIMEOUT;
            let bridge = async {
                if ws_bridge {
                    splice_browser_socket(
                        browser,
                        data,
                        &target,
                        &device_token,
                        suspension,
                        deadline,
                    )
                    .await
                } else {
                    bridge_browser_socket(
                        browser,
                        data,
                        &target,
                        &device_token,
                        &mut suspension,
                        deadline,
                    )
                    .await
                }
            };
            match timeout(SESSION_TRANSFER_TIMEOUT + TRANSFER_TIMEOUT, bridge).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "browser reverse WebSocket failed"),
                Err(error) => tracing::warn!(%error, "browser reverse WebSocket lifetime exceeded"),
            }
            drop(guard);
        }))
}

/// `FERRYX_RELAY_WS_SPLICE=0` keeps every browser bridge on the duplex path. Read per session.
fn ws_splice_enabled() -> bool {
    !std::env::var("FERRYX_RELAY_WS_SPLICE").is_ok_and(|value| value.trim() == "0")
}

/// Serves a browser bridge whose daemon opens the gateway WebSocket itself (ws-bridge): asks
/// for `target` with [`WsBridgeOpen`], waits for [`WsBridgeReady`], then splices the two sockets
/// frame by frame with no second WebSocket codec. A refusal, a malformed answer or no answer
/// within [`TRANSFER_TIMEOUT`] closes the browser as the duplex bridge does when its upgrade
/// fails.
async fn splice_browser_socket(
    mut browser: WebSocket,
    mut data: WebSocket,
    target: &str,
    device_token: &str,
    suspension: watch::Receiver<Option<String>>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    let open = WsBridgeOpen {
        v: WS_BRIDGE_VERSION,
        target: target.to_owned(),
        authorization: format!("Bearer {device_token}"),
    };
    let answer = timeout(TRANSFER_TIMEOUT, async {
        data.send(Message::Text(serde_json::to_string(&open)?.into()))
            .await?;
        loop {
            match data.recv().await {
                Some(Ok(Message::Text(text))) => {
                    return Ok::<_, anyhow::Error>(serde_json::from_str::<WsBridgeReady>(&text)?)
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(_)) => anyhow::bail!("ws bridge answered with a non-text frame"),
                Some(Err(error)) => return Err(error.into()),
                None => anyhow::bail!("ws bridge data half closed before it was ready"),
            }
        }
    })
    .await;
    let refusal = match answer {
        Ok(Ok(WsBridgeReady {
            v: WS_BRIDGE_VERSION,
            ready: true,
            ..
        })) => None,
        Ok(Ok(ready)) => Some(anyhow::anyhow!("ws bridge refused: {ready:?}")),
        Ok(Err(error)) => Some(error),
        Err(_) => Some(anyhow::anyhow!("ws bridge was not ready in time")),
    };
    if let Some(error) = refusal {
        let code = axum::extract::ws::close_code::ERROR;
        close_browser(&mut browser, code, "host disconnected").await;
        return Err(error);
    }
    proxy_sockets(
        browser,
        data,
        BrowserSide::Own,
        suspension,
        deadline,
        #[cfg(test)]
        None,
    )
    .await
}

/// The existing daemon unwraps tunnel Binary messages onto a TCP stream.
/// Use a bounded duplex stream to run a real WebSocket client over that stream,
/// including its HTTP upgrade, masking, fragmentation and control frames.
async fn bridge_browser_socket(
    mut browser: WebSocket,
    mut data: WebSocket,
    target: &str,
    device_token: &str,
    suspension: &mut watch::Receiver<Option<String>>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message as Wire;
    let is_browser = target.starts_with("/api/v1/browser/");
    let buffer_size = if is_browser {
        BROWSER_MAX_MESSAGE_SIZE
    } else {
        MAX_MESSAGE_SIZE
    };
    let (client_io, tunnel_io) = tokio::io::duplex(buffer_size);
    let (mut reader, mut writer) = tokio::io::split(tunnel_io);
    let tunnel = async {
        let result = async {
        // One read never needs to hold a whole message: tungstenite reassembles frames, so a
        // small read buffer bounds per-socket memory without limiting message size.
        let mut buffer = bytes::BytesMut::with_capacity(BRIDGE_READ_BUFFER);
        loop {
            tokio::select! {
                count = reader.read_buf(&mut buffer) => {
                    let count = count?;
                    if count == 0 {
                        timeout(TRANSFER_TIMEOUT, data.send(Message::Close(None))).await??;
                        return Ok::<(), anyhow::Error>(());
                    }
                    let chunk = buffer.split().freeze();
                    buffer.reserve(BRIDGE_READ_BUFFER);
                    timeout(TRANSFER_TIMEOUT, data.send(Message::Binary(chunk))).await??;
                }
                frame = data.recv() => match frame {
                    Some(Ok(Message::Binary(bytes))) => timeout(TRANSFER_TIMEOUT, writer.write_all(&bytes)).await??,
                    Some(Ok(Message::Text(text))) => timeout(TRANSFER_TIMEOUT, writer.write_all(text.as_bytes())).await??,
                    Some(Ok(Message::Close(_))) | None => { writer.shutdown().await?; return Ok(()); },
                    Some(Err(error)) => return Err(error.into()),
                    Some(Ok(_)) => {},
                }
            }
        }
        }
        .await;
        if result.is_err() {
            // End the inner stream so the application side sees the host go away and closes
            // the browser with a reason instead of waiting out its own timeout.
            let _ = timeout(TRANSFER_TIMEOUT, writer.shutdown()).await;
        }
        result
    };
    let application = async {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://localhost{target}").into_client_request()?;
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {device_token}").parse()?);
        let (mut daemon, _) = match timeout(
            TRANSFER_TIMEOUT,
            tokio_tungstenite::client_async(request, client_io),
        )
        .await
        {
            Ok(Ok(connected)) => connected,
            Ok(Err(error)) => {
                close_browser(
                    &mut browser,
                    axum::extract::ws::close_code::ERROR,
                    "host disconnected",
                )
                .await;
                return Err(anyhow::Error::from(error));
            }
            Err(error) => {
                close_browser(
                    &mut browser,
                    axum::extract::ws::close_code::ERROR,
                    "host disconnected",
                )
                .await;
                return Err(anyhow::Error::from(error));
            }
        };
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    close_browser(&mut browser, axum::extract::ws::close_code::AWAY, "session lifetime exceeded").await;
                    return Ok(());
                }
                reason = next_suspension_reason(suspension) => {
                    // A stopped owner's browser stream ends with the exact reason rather than
                    // being cut off by the tunnel dropping.
                    let frame = axum::extract::ws::CloseFrame {
                        code: axum::extract::ws::close_code::POLICY,
                        reason: reason.into(),
                    };
                    timeout(TRANSFER_TIMEOUT, browser.send(Message::Close(Some(frame)))).await??;
                    return Ok(());
                }
                frame = browser.recv() => {
                    let Some(frame) = frame else { return Ok::<(), anyhow::Error>(()); };
                    let frame = match frame? {
                        Message::Text(text) => Wire::Text(text.to_string().into()),
                        Message::Binary(bytes) => Wire::Binary(bytes),
                        Message::Ping(bytes) => Wire::Ping(bytes),
                        Message::Pong(bytes) => Wire::Pong(bytes),
                        Message::Close(frame) => Wire::Close(frame.map(|f| tokio_tungstenite::tungstenite::protocol::CloseFrame { code: f.code.into(), reason: f.reason.to_string().into() })),
                    };
                    let close = frame.is_close();
                    timeout(TRANSFER_TIMEOUT, daemon.send(frame)).await??;
                    if close {
                        while let Some(frame) = timeout(TRANSFER_TIMEOUT, daemon.next()).await? {
                            if let Wire::Close(_) = frame? {
                                // Receiving Close queued tungstenite's acknowledgement.
                                timeout(TRANSFER_TIMEOUT, browser.flush()).await??;
                                return Ok(());
                            }
                        }
                        anyhow::bail!("daemon closed without terminal close acknowledgement");
                    }
                }
                frame = daemon.next() => {
                    let frame = match frame {
                        Some(Ok(frame)) => frame,
                        None => {
                            close_browser(&mut browser, axum::extract::ws::close_code::ERROR, "host disconnected").await;
                            return Ok(());
                        }
                        Some(Err(error)) => {
                            close_browser(&mut browser, axum::extract::ws::close_code::ERROR, "host disconnected").await;
                            return Err(anyhow::Error::from(error));
                        }
                    };
                    let frame = match frame {
                        Wire::Text(text) => Message::Text(text.to_string().into()),
                        Wire::Binary(bytes) => Message::Binary(bytes),
                        Wire::Ping(bytes) => Message::Ping(bytes),
                        Wire::Pong(bytes) => Message::Pong(bytes),
                        Wire::Close(frame) => Message::Close(frame.map(|f| axum::extract::ws::CloseFrame { code: f.code.into(), reason: f.reason.to_string().into() })),
                        Wire::Frame(_) => continue,
                    };
                    let close = matches!(frame, Message::Close(_));
                    timeout(TRANSFER_TIMEOUT, browser.send(frame)).await??;
                    if close { return Ok(()); }
                }
            }
        }
    };
    tokio::pin!(tunnel);
    tokio::pin!(application);
    tokio::select! {
        result = &mut tunnel => match result {
            Ok(()) => timeout(TRANSFER_TIMEOUT, &mut application).await?,
            Err(error) => {
                // Let the application side deliver its "host disconnected" close first.
                let _ = timeout(TRANSFER_TIMEOUT, &mut application).await;
                Err(error)
            }
        },
        result = &mut application => {
            result?;
            // Flush the inner close frame before releasing the reverse channel.
            timeout(TRANSFER_TIMEOUT, &mut tunnel).await?
        },
    }
}

async fn pair_exchange_handler(
    State(state): State<RelayState>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    exchange_http(state, peer_ip(peer), None, request).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSessionRequest {
    pub machine_id: String,
    /// Absent from older clients, which get the default lifetime.
    #[serde(default)]
    pub session_kind: SessionKind,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSessionResponse {
    pub session_id: String,
    pub machine_id: String,
    pub opaque: bool,
    /// Echoes the honoured kind, so a client can tell this relay from one that predates kinds
    /// (which omits the field and cuts every session at the default lifetime).
    #[serde(default)]
    pub session_kind: SessionKind,
}

/// Reads the allocation query: absent or empty means the account-only allocation, `e2e=1`
/// (exactly once) admits a device token too. Anything else is `None` and answers 400.
fn attach_e2e_query(query: Option<&str>) -> Option<bool> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Some(false);
    };
    let mut e2e = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key != "e2e" || value != "1" || e2e {
            return None;
        }
        e2e = true;
    }
    Some(e2e)
}

/// The billing gate both attach authorizations share: an owner whose remote access is
/// suspended gets 402 `REMOTE_SUSPENDED` with the entitlement details clients branch on.
fn remote_entitlement_gate(
    account: &crate::account::service::AccountState,
    owner_user_id: &str,
) -> Result<(), crate::account::service::ApiError> {
    let now = crate::account::billing::routes::billing_now();
    let entitlement =
        crate::account::billing::routes::entitlement_for_user(account, owner_user_id, now)?;
    if entitlement.remote_allowed {
        return Ok(());
    }
    Err(crate::account::service::ApiError::new(
        StatusCode::PAYMENT_REQUIRED,
        "REMOTE_SUSPENDED",
        "remote access is suspended for this account",
    )
    .with_details(serde_json::json!({
        "plan": match entitlement.effective_plan {
            crate::account::billing::entitlement::PlanKey::Free => "free",
            crate::account::billing::entitlement::PlanKey::ProMonthly => "pro_monthly",
            crate::account::billing::entitlement::PlanKey::ProAnnual => "pro_annual",
            crate::account::billing::entitlement::PlanKey::TeamMonthly => "team_monthly",
            crate::account::billing::entitlement::PlanKey::TeamAnnual => "team_annual",
        },
        "status": match entitlement.status {
            crate::account::billing::entitlement::EntitlementStatus::Ok => "ok",
            crate::account::billing::entitlement::EntitlementStatus::OverLimit => "over_limit",
            crate::account::billing::entitlement::EntitlementStatus::PastDue => "past_due",
            crate::account::billing::entitlement::EntitlementStatus::Stopped => "stopped",
        },
        "graceEndsAt": entitlement.grace_ends_at,
        "stoppedAt": crate::account::service::owner_stopped_at(account, owner_user_id),
    })))
}

/// [`remote_entitlement_gate`] for a caller that is not an account session (a device token or
/// a pairing code): the gate applies to the machine's enrolled owner, and a machine that never
/// enrolled with this account is outside billing. A store read error refuses with 503 instead
/// of passing as "not enrolled". Runs the blocking store reads off the async runtime.
async fn enrolled_owner_entitlement_gate(
    account: Arc<crate::account::service::AccountState>,
    machine_id: String,
) -> Result<(), crate::account::service::ApiError> {
    crate::ipc::run_blocking(move || {
        Ok(
            match crate::account::service::try_enrolled_machine_by_id(&account, &machine_id) {
                Ok(Some(record)) => remote_entitlement_gate(&account, &record.owner_user_id),
                Ok(None) => Ok(()),
                Err(error) => Err(crate::account::service::ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "ACCOUNT_ENTITLEMENT_UNAVAILABLE",
                    format!("{}: {}", error.code, error.message),
                )),
            },
        )
    })
    .await
    .map_err(|error| crate::account::service::ApiError::internal(error.to_string()))
    .and_then(|gate| gate)
}

async fn attach_session_handler(
    State(state): State<RelayState>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    // Every answer to an encrypted allocation request says this relay speaks e2e, so a client
    // can tell this relay's 401 (a revoked token) from an older relay that lacks the route.
    let e2e_requested =
        url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes())
            .any(|(key, value)| key == "e2e" && value == "1");
    let mut response = attach_session(state, peer, headers, query, body).await;
    if e2e_requested {
        response
            .headers_mut()
            .insert(RELAY_E2E_HEADER, HeaderValue::from_static("1"));
    }
    response
}

async fn attach_session(
    state: RelayState,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    query: Option<String>,
    body: Bytes,
) -> Response {
    let ip = peer_ip(peer);
    if !state.admit(ip, Instant::now()) {
        // Paired clients pause their allocations for this long instead of retrying into the
        // same window, which every machine behind this address shares.
        let retry_after = state
            .admission_retry_after(ip, Instant::now())
            .as_secs()
            .max(1);
        let mut response = crate::account::service::ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "admission limit exceeded",
        )
        .into_response();
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("60")),
        );
        return response;
    }

    let Some(e2e) = attach_e2e_query(query.as_deref()) else {
        return crate::account::service::ApiError::new(
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "the only admissible query is e2e=1",
        )
        .into_response();
    };

    let account_state = state.account_state();
    if account_state.is_none() && !e2e {
        return crate::account::service::ApiError::new(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "relay is not an account origin",
        )
        .into_response();
    }

    let request: AttachSessionRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(error) => {
            return crate::account::service::ApiError::new(
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
                error.to_string(),
            )
            .into_response();
        }
    };

    // An account session bearer is resolved first, exactly as before. Only an `?e2e=1`
    // caller whose bearer is not an account session falls through to the device-token check.
    let authorized_by_account = match account_state.clone() {
        None => false,
        Some(account_state_clone) => {
            let auth_headers = headers.clone();
            let auth_machine_id = request.machine_id.clone();
            let auth_res: Result<bool, crate::account::service::ApiError> =
                crate::ipc::run_blocking(move || {
                    Ok((|| -> Result<bool, crate::account::service::ApiError> {
                        let user = match crate::account::service::authenticate_user(
                            &account_state_clone,
                            &auth_headers,
                        ) {
                            Ok(user) => user,
                            Err(_) if e2e => return Ok(false),
                            Err(error) => return Err(error),
                        };
                        let machine = crate::account::service::machine_for_owner(
                            &account_state_clone,
                            &user.user_id,
                            &auth_machine_id,
                        );
                        if machine.is_none() {
                            return Err(crate::account::service::ApiError::new(
                                StatusCode::NOT_FOUND,
                                "MACHINE_NOT_FOUND",
                                "no such machine on this account",
                            ));
                        }
                        if account_state_clone.deployment_mode.is_billing_enabled() {
                            remote_entitlement_gate(&account_state_clone, &user.user_id)?;
                        }
                        Ok(true)
                    })())
                })
                .await
                .map_err(|error| crate::account::service::ApiError::internal(error.to_string()))
                .and_then(|res| res);
            match auth_res {
                Ok(authorized) => authorized,
                Err(error) => return error.into_response(),
            }
        }
    };

    if !authorized_by_account {
        // Reached only with `?e2e=1`: the bearer must be a device token this machine accepts.
        let unauthorized = || {
            crate::account::service::ApiError::new(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "bearer is neither an account session nor a device token for this machine",
            )
            .into_response()
        };
        let Some(token) = device_bearer(&headers).map(str::to_owned) else {
            return unauthorized();
        };
        match state
            .authorize_device_token(&request.machine_id, &token)
            .await
        {
            Ok(true) => {}
            Ok(false) => return unauthorized(),
            Err(status) => return device_token_unconfirmed(status),
        }
        if let Some(account) = account_state
            .clone()
            .filter(|account| account.deployment_mode.is_billing_enabled())
        {
            // The same owner entitlement gate host_http_handler applies to device tokens.
            if let Err(error) =
                enrolled_owner_entitlement_gate(account, request.machine_id.clone()).await
            {
                return error.into_response();
            }
        }
    }

    let channel = {
        let channels = state.inner.control_channels.lock();
        channels.get(&request.machine_id).cloned()
    };
    let Some(channel) = channel else {
        return crate::account::service::ApiError::new(
            StatusCode::CONFLICT,
            "MACHINE_OFFLINE",
            "machine is offline",
        )
        .into_response();
    };
    if channel.tx.is_closed() {
        return crate::account::service::ApiError::new(
            StatusCode::CONFLICT,
            "MACHINE_OFFLINE",
            "machine is offline",
        )
        .into_response();
    }

    let session_id = uuid::Uuid::new_v4().to_string();
    match state.try_issue_session_of_kind(
        &request.machine_id,
        &session_id,
        Some(channel.generation),
        true,
        request.session_kind,
    ) {
        Ok(()) => {}
        Err(IssueRejection::Busy) => {
            return crate::account::service::ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "RELAY_BUSY",
                "the relay has too many sessions waiting for this machine; retry shortly",
            )
            .into_response();
        }
        Err(IssueRejection::Offline | IssueRejection::StaleGeneration) => {
            return crate::account::service::ApiError::new(
                StatusCode::CONFLICT,
                "MACHINE_OFFLINE",
                "machine is offline",
            )
            .into_response();
        }
    }

    Json(AttachSessionResponse {
        session_id,
        machine_id: request.machine_id,
        opaque: true,
        session_kind: request.session_kind,
    })
    .into_response()
}

/// Answers a device-token check that never reached a verdict from the host. The token was not
/// refused, so this must never be a 401: clients treat 401 as a revoked credential.
fn device_token_unconfirmed(status: StatusCode) -> Response {
    // The token could not be checked because no control channel reaches the machine.
    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
        return crate::account::service::ApiError::new(
            StatusCode::CONFLICT,
            "MACHINE_OFFLINE",
            "machine is offline",
        )
        .into_response();
    }
    crate::account::service::ApiError::new(
        StatusCode::BAD_GATEWAY,
        "HOST_UNAVAILABLE",
        "the machine could not confirm this device token",
    )
    .into_response()
}

/// `GET /host/{machine}/api/v1/browser/engine`, the headless engine's install status: forwarded
/// like any other HTTP route. Its own route, because `browser/{browser_id}` is the screencast
/// socket and would otherwise take `engine` as a browser id and demand a WebSocket upgrade.
async fn host_browser_engine_handler(
    state: State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    host_http_handler(
        state,
        AxumPath((machine, "browser/engine".into())),
        peer,
        request,
    )
    .await
}

async fn host_http_handler(
    State(state): State<RelayState>,
    AxumPath((machine, path)): AxumPath<(String, String)>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    // The route is validated as the raw, undecoded request path (the bytes that are forwarded):
    // axum's wildcard is already percent-decoded, so an encoded `<hostUrl>:<id>` session ref
    // would arrive as extra and empty segments.
    let raw_route = request
        .uri()
        .path()
        .strip_prefix(&format!("/host/{machine}/api/v1/"))
        .unwrap_or_default();
    if !allowed_http_route(request.method(), raw_route) {
        return Err(StatusCode::FORBIDDEN);
    }
    // A refused query answers with the frozen machine envelope every other refusal on this
    // surface uses, so the caller sees a typed INVALID_REQUEST instead of the bodyless 400 a
    // bare `StatusCode` becomes. Only the reference-chat routes took that shape in this batch;
    // every other route keeps the parent's bodyless 400, which is the shape the machine's own
    // handlers still answer on those paths.
    if let Err(status) = validate_http_query(&path, request.uri().query()) {
        if reference_chat_http_path(&path) {
            return Ok(crate::remote::server::machine_error_with_details(
                status,
                "INVALID_REQUEST",
                "the forwarded query is not admissible on this route",
                serde_json::Map::new(),
            ));
        }
        return Err(status);
    }
    if path == "pair/exchange" && request.method() == Method::POST {
        return exchange_http(state, peer_ip(peer), Some(&machine), request).await;
    }
    if let Err(refusal) = plaintext_gate(
        &state,
        request.headers(),
        &machine,
        &format!("/api/v1/{path}"),
    ) {
        return Ok(refusal);
    }
    let (parts, body) = request.into_parts();
    if let Some(account_state) = state.account_state() {
        // An account session bearer is resolved against the account store first and is never
        // used to probe the target host: probing with it would hand one account's session to
        // another account's machine. Only a bearer that is not an account session is treated
        // as a candidate device token and validated against the host.
        let auth_headers = parts.headers.clone();
        let auth_machine = machine.clone();
        let auth_state = account_state.clone();
        let session_gate: Result<
            Result<Option<String>, crate::account::service::ApiError>,
            StatusCode,
        > = crate::ipc::run_blocking(move || {
            Ok(
                (|| -> Result<Option<String>, crate::account::service::ApiError> {
                    let Ok(user) =
                        crate::account::service::authenticate_user(&auth_state, &auth_headers)
                    else {
                        return Ok(None);
                    };
                    if crate::account::service::machine_for_owner(
                        &auth_state,
                        &user.user_id,
                        &auth_machine,
                    )
                    .is_none()
                    {
                        return Err(crate::account::service::ApiError::new(
                            StatusCode::NOT_FOUND,
                            "MACHINE_NOT_FOUND",
                            "no such machine on this account",
                        ));
                    }
                    Ok(Some(user.user_id))
                })(),
            )
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
        let session_owner = match session_gate {
            Ok(Ok(owner)) => owner,
            Ok(Err(error)) => return Ok(error.into_response()),
            Err(status) => return Err(status),
        };

        if let Some(owner_user_id) = session_owner {
            if account_state.deployment_mode.is_billing_enabled() {
                let billing_state = account_state.clone();
                let gate = crate::ipc::run_blocking(move || {
                    Ok(remote_entitlement_gate(&billing_state, &owner_user_id))
                })
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                if let Err(error) = gate {
                    return Ok(error.into_response());
                }
            }
        } else {
            let bearer_token = device_bearer(&parts.headers);
            let ip = peer_ip(peer);
            if bearer_token.is_some() && state.device_token_locked_out(ip) {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            let device_authorized = match bearer_token {
                Some(token) => match state.check_device_token(&machine, token).await {
                    Ok(DeviceTokenCheck::Authorized) => true,
                    Ok(DeviceTokenCheck::Refused) => {
                        state.record_device_token_refusal(ip);
                        false
                    }
                    Ok(DeviceTokenCheck::RefusedCached) => false,
                    Err(status) => return Ok(device_token_unconfirmed(status)),
                },
                None => false,
            };
            if !device_authorized {
                // Neither an account session nor a device token the host accepts: answer with
                // the account service's own typed refusal for the bearer.
                let refusal_headers = parts.headers.clone();
                let refusal_state = account_state.clone();
                let refusal: Result<crate::account::service::ApiError, StatusCode> =
                    crate::ipc::run_blocking(move || {
                        Ok(crate::account::service::authenticate_user(
                            &refusal_state,
                            &refusal_headers,
                        )
                        .err()
                        .unwrap_or_else(|| {
                            crate::account::service::ApiError::new(
                                StatusCode::UNAUTHORIZED,
                                "UNAUTHORIZED",
                                "unknown or expired session",
                            )
                        }))
                    })
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
                return match refusal {
                    Ok(error) => Ok(error.into_response()),
                    Err(status) => Err(status),
                };
            }
            if account_state.deployment_mode.is_billing_enabled() {
                if let Err(error) =
                    enrolled_owner_entitlement_gate(account_state.clone(), machine.clone()).await
                {
                    return Ok(error.into_response());
                }
            }
        }
    }
    let uri_path = parts
        .uri
        .path()
        .strip_prefix(&format!("/host/{machine}"))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let target = match parts.uri.query() {
        Some(query) => format!("{uri_path}?{query}"),
        None => uri_path.to_owned(),
    };
    let body_limit = forwarded_body_limit(&parts.method, &path, uri_path);
    let body = to_bytes(body, body_limit)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    // Only the relay itself may name a pairing client to the gateway.
    let mut headers = parts.headers;
    headers.remove(crate::remote::server::PAIRING_PEER_HEADER);
    proxy_http(
        &state,
        &machine,
        None,
        parts.method,
        &target,
        headers,
        body.to_vec(),
    )
    .await
}

/// The bound on a forwarded request body; `route` is the path below `/api/v1/` and `uri_path`
/// the whole one. The generic bound is 64 KiB. The reference-chat file lane carries a base64
/// image, so its paths get the bound derived from the frozen attachment limit; a supervisor chat
/// send carries its images base64 too, so it gets the hub's send-turn bound. Only routes
/// allowed_http_route has already admitted reach here.
fn forwarded_body_limit(method: &Method, route: &str, uri_path: &str) -> usize {
    if reference_chat_http_path(route) {
        REFERENCE_CHAT_RELAY_BODY_MAX
    } else if voice_http_path(route) {
        VOICE_RELAY_BODY_MAX
    } else if route.starts_with("structured-chat/") {
        STRUCTURED_CHAT_RELAY_BODY_MAX
    } else if supervisor_chat_turn(method, uri_path) {
        ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX
    } else {
        64 * 1024
    }
}

const MAX_HTTP_SIZE: usize = 8 * 1024 * 1024;

/// One voice recording or one spoken reply, base64 in a JSON envelope: the daemon admits an
/// 8 MiB WAV, so the relay admits the same shape instead of the generic 64 KiB body bound.
const VOICE_RELAY_BODY_MAX: usize = 12 * 1024 * 1024;

/// The voice routes the relay may forward; everything else keeps the generic bound.
/// `path` is the route after `/api/v1/` (the `{*path}` wildcard), as `reference_chat_http_path`
/// takes it.
fn voice_http_path(path: &str) -> bool {
    matches!(path, "voice/transcribe" | "voice/speak" | "voice/status")
}

/// The host's own structured-chat body bound (`STRUCTURED_CHAT_BODY_MAX` in the gateway): text
/// and attachment paths, never file bytes.
const STRUCTURED_CHAT_RELAY_BODY_MAX: usize = 256 * 1024;

/// The relay budget for a structured-chat request. A turn waits on the provider's own request
/// deadline (120 s for codex and claude); the events long-poll waits the host's poll timeout.
fn structured_chat_budget(method: &Method, path: &str) -> Option<Duration> {
    if structured_chat_long_poll(method, path) {
        return Some(
            crate::structured_chat::store::EVENTS_LONG_POLL_TIMEOUT + Duration::from_secs(15),
        );
    }
    structured_chat_route(path).map(|_| Duration::from_secs(120 + 15))
}
/// Most informational (1xx) responses one forwarded request may receive before its final one.
const MAX_INFORMATIONAL_RESPONSES: usize = 8;
/// How long a request on a pooled (idle) data channel waits for its first response byte before
/// the channel is presumed dead and the request is replayed on a fresh one.
const POOLED_FIRST_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounds a whole streamed response body; each read also waits at most `TRANSFER_TIMEOUT`.
const STREAMED_BODY_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// A response that declares a body of at most this many bytes is read whole, so its channel
/// returns to the pool as soon as the response is built.
const STREAM_MIN_BODY: usize = 64 * 1024;
/// Largest piece a streamed body hands the client at a time, and how many it queues.
const STREAM_CHUNK_MAX: usize = 64 * 1024;
const STREAM_QUEUE_CHUNKS: usize = 8;

/// How large a forwarded response one reference-chat route may return.
///
/// A staged-file preview is JSON carrying base64 of up to ATTACHMENT_MAX_FILE_BYTES, which the
/// generic 8 MiB response bound refuses with 502. The bound is derived from that frozen limit,
/// rounded up to whole base64 quads, plus headroom for the JSON envelope and response headers,
/// and applies only to the reference-chat paths the allowlist admits.
const REFERENCE_CHAT_RELAY_RESPONSE_MAX: usize =
    (crate::scoped_contracts::ATTACHMENT_MAX_FILE_BYTES as usize).div_ceil(3) * 4 + 64 * 1024;

// This literal HTTP endpoint must outrank /terminal/{terminal_id}. Reuse the
// same method/query/body checks; no other terminal path becomes an HTTP proxy.
async fn terminal_preferences_handler(
    state: State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    host_http_handler(
        state,
        AxumPath((machine, "terminal/preferences".into())),
        peer,
        request,
    )
    .await
}

// These literal HTTP endpoints must outrank /browser/{browser_id} so that
// HTTP discovery requests are forwarded to HTTP endpoints rather than captured
// by the WebSocket upgrade handler.
async fn browser_command_http_handler(
    state: State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    host_http_handler(
        state,
        AxumPath((machine, "browser/command".into())),
        peer,
        request,
    )
    .await
}

async fn browser_sessions_http_handler(
    state: State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    host_http_handler(
        state,
        AxumPath((machine, "browser/sessions".into())),
        peer,
        request,
    )
    .await
}

async fn browser_identify_http_handler(
    state: State<RelayState>,
    AxumPath(machine): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    host_http_handler(
        state,
        AxumPath((machine, "browser/identify".into())),
        peer,
        request,
    )
    .await
}

/// Routes exclusive to authenticated Noise IK transports. API paths omit `/api/v1/`;
/// `id` represents a dynamic segment, while `__ferryx` paths are outside the API prefix.
pub const E2E_ONLY_ROUTES: &[(&str, &[&str])] = &[
    ("POST", &["agent-control", "inbox"]),
    ("POST", &["agent-control", "inbox", "id", "answer"]),
    ("POST", &["agent-control", "inbox", "id", "cancel"]),
    ("POST", &["agent-control", "inbox", "secret"]),
    ("POST", &["agent-control", "sessions", "id", "triage"]),
    (
        "POST",
        &["agent-control", "sessions", "id", "scheduled-send"],
    ),
    ("GET", &["agent-history", "search"]),
    ("POST", &["device-logs"]),
    ("GET", &["tunnel", "tcp"]),
    ("GET", &["tunnel", "tcp", "preview"]),
    ("POST", &["worktrees", "commit"]),
    ("POST", &["worktrees", "push"]),
    ("POST", &["github", "pr", "create"]),
    ("POST", &["github", "pr", "merge"]),
    ("POST", &["approvals", "issue"]),
    ("POST", &["worktrees", "land"]),
    ("GET", &["agent-accounts"]),
    ("POST", &["agent-accounts", "toggle"]),
    ("POST", &["web-login", "ticket"]),
    ("GET", &["__ferryx", "web"]),
    ("POST", &["__ferryx", "web", "exchange"]),
    ("GET", &["web-login", "session"]),
    ("POST", &["web-login", "rotate"]),
    ("POST", &["web-login", "logout"]),
    ("POST", &["supervisor", "peer", "read"]),
    ("POST", &["supervisor", "peer", "converse"]),
    ("POST", &["supervisor", "peer", "control"]),
    ("POST", &["supervisor", "peer", "chat"]),
    ("POST", &["supervisor", "peer", "memory-sync"]),
    ("POST", &["supervisor", "peer", "chat-attachment"]),
    ("POST", &["workspace", "worktree-file-read"]),
];

/// Mail routes exclusive to authenticated Noise IK transports (never plaintext relay).
pub const MAIL_E2E_ONLY_ROUTES: &[(&str, &[&str])] = &[
    ("POST", &["mail", "call"]),
    ("GET", &["mail", "status"]),
    ("GET", &["mail", "events"]),
    ("GET", &["mail", "attachments", "download"]),
];

/// Plaintext proxy allowlist; routes in [`E2E_ONLY_ROUTES`] and [`MAIL_E2E_ONLY_ROUTES`] must
/// stay excluded.
pub(super) fn allowed_http_route(method: &Method, path: &str) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    // Only the session ref of a direct stop or a decision tap may carry %XX escapes: a paired
    // computer's host id is a URL, so its ref travels as one percent-encoded segment.
    let ref_position = match (method.as_str(), parts.as_slice()) {
        ("POST", ["sessions", _, "stop"]) => Some(1),
        ("POST", ["supervisor", "decisions", _, "answer"]) => Some(2),
        _ => None,
    };
    if parts.iter().enumerate().any(|(index, part)| {
        part.is_empty()
            || matches!(*part, "." | "..")
            || if Some(index) == ref_position {
                !encoded_session_ref_is_admissible(part)
            } else {
                // The route is split raw, then each segment is decoded and held to the old
                // character rule, so `daemon-session%3Aabc` is `daemon-session:abc` as it was
                // when the wildcard arrived decoded, while `%2F`, `%20`, controls, malformed
                // escapes and encoded dot segments stay refused.
                !decoded_segment(part).is_some_and(|decoded| {
                    !matches!(decoded.as_slice(), b"." | b"..")
                        && decoded.iter().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(b, b'-' | b'_' | b':' | b'.' | b'~')
                        })
                })
            }
    }) {
        return false;
    }
    if matches!(
        (method.as_str(), parts.as_slice()),
        ("GET", ["agent-history", "search"])
    ) {
        return false;
    }
    matches!(
        (method.as_str(), parts.as_slice()),
        ("GET", ["health" | "capabilities" | "sessions" | "resources"])
            | ("POST", ["sessions"])
            | ("GET" | "DELETE", ["sessions", _])
            | ("GET", ["fs", "directories"])
            | ("GET", ["fs", "repositories"])
            | ("GET" | "POST", ["workspace", "projects"])
            | ("DELETE", ["workspace", "projects", _])
            | ("GET", ["workspace", "sidebar"])
            | ("GET" | "POST" | "DELETE", ["workspace", "worktrees"])
            | ("GET", ["workspace", "worktrees", "status"])
            | ("GET", ["workspace", "operations", _])
            | ("GET", ["workspace", "state"])
            | ("GET", ["terminal", "preferences"])
            // The supervisor voice call: the phone reads the speech status, posts a recording
            // and receives the spoken reply through the same machine routes the desktop uses.
            | ("GET", ["voice", "status"])
            | ("POST", ["voice", "transcribe" | "speak"])
            | ("GET", ["browser", "sessions" | "identify"])
            // One browser command on the host's own browser backend, on the same closed
            // command whitelist and driver-lease guard the remote UI already goes through.
            // `browserRemoteV1` is advertised by the host and required by the caller.
            | ("POST", ["browser", "command"])
            // A host with no desktop app attached opens, closes and installs its own headless
            // browser; the host refuses all three for a non-Control device.
            | ("POST", ["browser", "sessions"])
            | ("DELETE", ["browser", "sessions", _])
            | ("POST", ["browser", "engine", "install"])
            // ... and reads how that install stands, for a phone whose events socket missed it.
            | ("GET", ["browser", "engine"])
            | ("POST", ["workspace", "select" | "selection"])
            // Paired desktop machine reads/uploads. Paste-upload and file-write chunks are
            // 32 KiB raw, which stays under the 64 KiB forwarded-body bound once base64 + JSON wrapped.
            | ("POST", ["workspace", "file-read" | "paste-upload" | "file-write" | "file-list" | "file-mkdir"])
            | ("POST", ["pair", "exchange"])
            | ("POST", ["direct", "offer"])
            | ("GET", ["push", "vapid-public-key"])
            | ("POST", ["push", "subscribe" | "unsubscribe" | "preferences" | "apns"])
            | ("POST", ["push", "apns", "unsubscribe"])
            | ("POST", ["push", "test" | "session-mute" | "panel-presence"])
            | ("GET", ["session", _])
            | ("GET", ["agent-history", _])
            // Reference chat (plan task 13). The relay only admits the frozen route table;
            // the machine's own gateway authenticates, fences the target and enforces the
            // read-only policy, exactly as it does for a direct caller.
            | ("GET", ["reference-chat", _, "history" | "screen" | "prompt" | "files"])
            | ("GET", ["reference-chat", _, "payload"])
            | ("POST", ["reference-chat", _, "submit" | "stop" | "answer" | "files" | "acknowledge-outcome" | "control"])
            | ("GET" | "DELETE", ["reference-chat", _, "files", _])
            // Structured chat: the host's own route table, one arm per method. The machine's
            // gateway authenticates, requires Control for every write and resolves a terminal
            // binding against its own sessions, exactly as it does for a direct caller.
            | ("GET" | "POST", ["structured-chat", "sessions"])
            // A paired desktop opens the chat beside one of this host's panes; the gateway
            // resolves the directory from its own session, so no path crosses.
            | ("POST", ["structured-chat", "sessions", "open-for-pane"])
            | ("DELETE", ["structured-chat", "sessions", _])
            | (
                "GET",
                ["structured-chat", "sessions", _, "history" | "events" | "capabilities" | "commands" | "tree" | "stats"]
            )
            | (
                "POST",
                [
                    "structured-chat",
                    "sessions",
                    _,
                    "turns" | "steer" | "interrupt" | "rollback" | "clear" | "compact" | "resume"
                        | "navigate-tree" | "fork" | "clone" | "edit-message" | "reload"
                ]
            )
            | ("PUT", ["structured-chat", "sessions", _, "settings" | "name"])
            | ("POST", ["structured-chat", "sessions", _, "approvals" | "extension-ui", _])
            | ("POST", ["structured-chat", "sessions", _, "queue", "clear"])
            | ("PUT", ["structured-chat", "sessions", _, "models", "preferences"])
            | ("GET", ["structured-chat", "sessions", _, "media", _, _])
            // Agent control. Reads and mutations are separate paths so a dropped mutation
            // reply is outcome-unknown and a dropped wait stays a timeout.
            | ("GET", ["agent-control", "sessions" | "events"])
            | ("GET", ["agent-control", "sessions", _])
            | ("GET", ["agent-control", "sessions", _, "wait"])
            | ("POST", ["agent-control", "sessions", _, "send" | "answer" | "stop" | "ack"])
            | ("POST", ["agent-control", "spawn"])
            // Direct session stop by `<hostId>:<backendSessionId>` and an owner's decision tap;
            // the machine authorizes the device and fences the stale screen revision.
            | ("POST", ["sessions", _, "stop"])
            | ("POST", ["supervisor", "decisions", _, "answer"])
            | ("POST", ["supervisor", "actions", _, "undo"])
            // Supervisor view. The lane key rides in the pause body, never in the path.
            | ("GET", ["supervisor"])
            | ("POST", ["supervisor", "pause" | "start"])
            // Supervisor bot management (plan per-supervisor-lease D22).
            | ("GET" | "POST", ["supervisor", "bots"])
            | ("POST", ["supervisor", "bots", "unhost"])
            | ("POST", ["supervisor", "bots", _, "rename" | "host" | "move" | "delete"])
            // Unified supervisor API (todo 13). The machine authorizes the device and derives
            // the actor; the relay only admits the route shape.
            | ("POST", ["supervisor", "request"])
            | ("GET", ["supervisor", "conversation"])
            // The pull-request lane (owner only on the machine, like the panel).
            | ("GET", ["supervisor", "prs"])
            | ("GET" | "POST", ["supervisor", "memory"])
            // Supervisor chat device routes (plan goat-supervisor-lease-chat-ui). The machine
            // authorizes the device and maps each route to one chat op; harness writes and the
            // hub's `/sync/*` merges have no device route. The two `supervisor/peer/*` chat
            // routes stay end-to-end only (E2E_ONLY_ROUTES).
            | ("POST", ["supervisor", "chat", "attachments"])
            | ("GET" | "POST", ["supervisor", "chat", "threads"])
            | ("GET", ["supervisor", "chat", "threads", _])
            | ("POST", ["supervisor", "chat", "threads", _, "children" | "turns"])
            | ("POST", ["supervisor", "chat", "threads", _, "turns", _, "cancel"])
            | ("GET", ["supervisor", "chat", "threads", _, "events"])
            | ("GET", ["supervisor", "chat", "outbox"])
            | ("DELETE", ["supervisor", "chat", "outbox", _])
            | ("GET", ["supervisor", "harnesses"])
            | ("GET", ["supervisor", "harnesses", "discover"])
            | ("GET", ["supervisor", "runtime-stamps"])
            | ("GET" | "POST", ["supervisor", "memories"])
            | ("DELETE", ["supervisor", "memories", _])
            // Supervisor lease daemon routes (plan tasks 5 and 8). `GET supervisor/checkpoint`
            // is deliberately absent: the checkpoint carries tokens and this proxied route
            // forwards plaintext bodies, so it travels only over the paired end-to-end channel.
            | ("POST", ["supervisor", "observe" | "release-to" | "fence" | "lane-lifecycle"])
            // Remote vault leases (vaultRemoteLeaseV1). The machine authenticates the device and
            // checks its bound attach key; the grant is sealed to that key, so the relay only ever
            // carries ciphertext for the secret.
            | ("POST", ["vault", "lease"])
            | ("GET", ["vault", "revocations", "page"])
            | ("GET", ["attach"])
    )
}

/// One raw path segment with its `%XX` escapes decoded. `None` for a malformed escape.
fn decoded_segment(segment: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let digit = |b: Option<u8>| b.and_then(|b| (b as char).to_digit(16));
            let (Some(hi), Some(lo)) = (digit(bytes.next()), digit(bytes.next())) else {
                return None;
            };
            decoded.push((hi * 16 + lo) as u8);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

/// One raw path segment holding a session ref: plain route characters or valid `%XX` escapes,
/// decoding to non-empty UTF-8 without control characters, and never to a dot segment. An
/// escaped `/` stays inside the segment; it is never a separator.
fn encoded_session_ref_is_admissible(segment: &str) -> bool {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let digit = |b: Option<u8>| b.and_then(|b| (b as char).to_digit(16));
                let (Some(hi), Some(lo)) = (digit(bytes.next()), digit(bytes.next())) else {
                    return false;
                };
                decoded.push((hi * 16 + lo) as u8);
            }
            b if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.' | b'~') => {
                decoded.push(b)
            }
            _ => return false,
        }
    }
    match String::from_utf8(decoded) {
        Ok(decoded) => {
            !decoded.is_empty()
                && !matches!(decoded.as_str(), "." | "..")
                && !decoded.chars().any(char::is_control)
        }
        Err(_) => false,
    }
}

/// How large a forwarded body one reference-chat route may carry.
///
/// The file lane's stage payload is base64 over the frozen ATTACHMENT_MAX_FILE_BYTES, which the
/// generic 64 KiB forwarded-body bound would refuse before the machine ever saw it. The bound is
/// derived from that frozen limit and applies only to the reference-chat paths the allowlist
/// above already admits.
const REFERENCE_CHAT_RELAY_BODY_MAX: usize =
    (crate::scoped_contracts::ATTACHMENT_MAX_FILE_BYTES as usize / 3) * 4 + 64 * 1024;

/// Is this forwarded path one of the reference-chat routes?
fn reference_chat_http_path(path: &str) -> bool {
    path.starts_with("reference-chat/")
}

fn decode_http_query_component(value: &str) -> Result<String, StatusCode> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => {
                let hi = bytes
                    .next()
                    .and_then(|b| (b as char).to_digit(16))
                    .ok_or(StatusCode::BAD_REQUEST)?;
                let lo = bytes
                    .next()
                    .and_then(|b| (b as char).to_digit(16))
                    .ok_or(StatusCode::BAD_REQUEST)?;
                (hi * 16 + lo) as u8
            }
            byte => byte,
        });
    }
    String::from_utf8(decoded).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(super) fn validate_http_query(path: &str, query: Option<&str>) -> Result<(), StatusCode> {
    let Some(query) = query else {
        return Ok(());
    };
    if query.len() > 16 * 1024 {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Validate one decoded view, but forward the original bytes without decoding
    // again: a literal %2F in a filename must not become a separator.
    let bytes = query.as_bytes();
    for (i, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    // The fields the host's own `ReferenceChatReadQuery` declares. `history`, `screen`,
    // `prompt` and the staged-file routes all deserialize that one struct, so a field it
    // accepts must not be refused here.
    let reference_chat_read_fields: &[&str] = &[
        "hostId",
        "ownerId",
        "epoch",
        "backendSessionId",
        "providerSessionId",
        "registryId",
        "limit",
        "cursor",
        "cursorStream",
        "after",
    ];
    let allowed: &[&str] = match path.split('/').collect::<Vec<_>>().as_slice() {
        ["fs", "directories"] => &["path", "includeHidden"],
        ["fs", "repositories"] => &["path", "depth", "includeHidden"],
        ["browser", "sessions"] | ["browser", "identify"] => &["workspaceId", "worktreeSlug"],
        ["workspace", "worktrees"] => &["workspaceId"],
        // The remote sidebar lists desktop-scoped projects (`?scope=desktopLocal`).
        ["workspace", "projects"] => &["scope"],
        ["workspace", "worktrees", "status"] => &["workspaceId", "wsId", "slug"],
        // Session listing is workspace-scoped; a single session is epoch-fenced.
        ["sessions"] => &["workspaceId", "daemonEpoch"],
        ["sessions", _] => &["daemonEpoch"],
        // Chat history pages by limit/cursor. Without this the relay answers 400 and the
        // remote chat view stays empty even though the machine serves the route.
        ["agent-history", _] => &["limit", "cursor"],
        // Reference chat. A read names its whole target in the query; `history`, `screen`,
        // `prompt` and the staged-file routes all deserialize the host's own
        // `ReferenceChatReadQuery`, so they admit exactly its fields. A mutation's target
        // travels in its own envelope body, so its query must stay empty.
        ["reference-chat", _, "history" | "screen" | "prompt" | "acknowledge-outcome"] => {
            reference_chat_read_fields
        }
        // The payload handler reads the target fence and `ref`. Paging fields are history-only.
        ["reference-chat", _, "payload"] => &[
            "hostId",
            "ownerId",
            "epoch",
            "backendSessionId",
            "providerSessionId",
            "registryId",
            "ref",
        ],
        ["reference-chat", _, "files"] => reference_chat_read_fields,
        ["reference-chat", _, "files", _] => reference_chat_read_fields,
        ["agent-control", "events"] => &["after", "instance"],
        // Structured chat reads page by sequence; only `history` walks backwards.
        ["structured-chat", "sessions", _, "history"] => &["after", "before", "limit"],
        ["structured-chat", "sessions", _, "events"] => &["after"],
        ["supervisor", "conversation"] => &["projectId", "after", "supervisorId"],
        ["supervisor", "transcript"] => &["cursor", "supervisorId"],
        ["supervisor", "chat", "threads"] => &[
            "projectBinding",
            "parentThreadId",
            "topLevelOnly",
            "limit",
            "supervisorId",
        ],
        ["supervisor", "chat", "threads", _, "events"] => {
            &["sinceRevision", "limit", "supervisorId"]
        }
        ["supervisor", "runtime-stamps"] => &["threadId", "limit", "supervisorId"],
        ["supervisor", "memories"] => &[
            "scope",
            "projectBinding",
            "threadId",
            "q",
            "sinceRevision",
            "includeDeleted",
            "limit",
            "supervisorId",
        ],
        ["supervisor", ..] => &["supervisorId"],
        ["agent-control", "sessions", _, "wait"] => {
            &["until", "after", "instance", "timeoutMs", "revision"]
        }
        // A remote vault broker polls revocations by cursor and ring epoch
        // (remote/server.rs VaultRevocationPageQuery); without these the relay answers 400 and
        // a revoke never reaches the remote.
        ["vault", "revocations", "page"] => &["after", "epoch"],
        _ => &[],
    };
    let mut seen = std::collections::HashSet::new();
    for field in query.split('&').filter(|field| !field.is_empty()) {
        let (key, value) = field.split_once('=').ok_or(StatusCode::BAD_REQUEST)?;
        let key = decode_http_query_component(key)?;
        let value = decode_http_query_component(value)?;
        if !allowed.contains(&key.as_str())
            || !seen.insert(key.clone())
            || value.chars().any(char::is_control)
            || (key == "includeHidden" && !matches!(value.as_str(), "true" | "false"))
            || (key == "depth" && !matches!(value.as_str(), "1" | "2" | "3" | "4"))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(())
}

async fn exchange_http(
    state: RelayState,
    ip: IpAddr,
    machine: Option<&str>,
    request: Request<Body>,
) -> Result<Response, StatusCode> {
    let body = to_bytes(request.into_body(), MAX_MESSAGE_SIZE)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let payload: PublicPairExchangeRequest =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut claim = match state.claim_pairing(ip, &payload, machine) {
        Ok(claim) => claim,
        // A locked-out source is told it is rate limited and when to retry, not that its
        // code was wrong.
        Err(StatusCode::TOO_MANY_REQUESTS) => {
            let retry_after = state.pairing_retry_after(ip).as_secs().max(1);
            let mut response = crate::account::service::ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "pairing_rate_limited",
                "too many pairing attempts; wait before trying again",
            )
            .into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("60")),
            );
            return Ok(response);
        }
        Err(status) => return Err(status),
    };
    // The loopback gateway calls its pairing secret `code`.
    let body = serde_json::to_vec(&serde_json::json!({
        "code": claim.pairing_token,
        "pairingToken": claim.pairing_token,
        "deviceName": payload.device_name,
        "installationId": payload.installation_id,
        "attachPublicKey": payload.attach_public_key,
    }))
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/json".parse().unwrap());
    // The gateway keys its per-source PIN failure budget on this address.
    headers.insert(
        crate::remote::server::PAIRING_PEER_HEADER,
        HeaderValue::from_str(&ip.to_string()).unwrap(),
    );
    // The owner's entitlement is checked before the host mints anything: a suspended owner
    // must never end up with a paired device on the machine.
    if let Some(account) = state
        .account_state()
        .filter(|account| account.deployment_mode.is_billing_enabled())
    {
        if let Err(error) = enrolled_owner_entitlement_gate(account, claim.machine_id.clone()).await
        {
            claim.rollback();
            return Ok(error.into_response());
        }
    }
    let response = proxy_http(
        &state,
        &claim.machine_id,
        Some(claim.control_generation),
        Method::POST,
        "/api/v1/pair/exchange",
        headers,
        body,
    )
    .await?;
    if response.status().is_success() {
        #[derive(Deserialize)]
        struct IssuedDeviceToken {
            token: String,
        }
        // The host accepted the code and consumed it on its side, so the claim is spent
        // whatever happens to the answer: rolling it back would offer a code the host already
        // refuses.
        claim.commit();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, MAX_HTTP_SIZE)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let issued: IssuedDeviceToken =
            serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_GATEWAY)?;
        if issued.token.is_empty() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        state.register_device_token(&claim.machine_id, &issued.token);
        return Ok(Response::from_parts(parts, Body::from(body)));
    }
    claim.rollback();
    Ok(response)
}

fn hop_header(name: &str, headers: &HeaderMap) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) || headers.get_all("connection").iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|v| v.split(',').any(|h| h.trim().eq_ignore_ascii_case(name)))
    })
}

async fn proxy_http(
    state: &RelayState,
    machine: &str,
    expected_generation: Option<u64>,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Result<Response, StatusCode> {
    // HTTP/1.1 defaults to keep-alive, so a cleanly framed response leaves the
    // data channel reusable for the next request to the same machine.
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n",
        body.len()
    )
    .into_bytes();
    for (name, value) in &headers {
        if name == "host" || name == "content-length" || hop_header(name.as_str(), &headers) {
            continue;
        }
        raw.extend_from_slice(name.as_str().as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend_from_slice(value.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"\r\n");
    let mutation = outcome_unknown_mutation(&method, path);
    let request_id = if mutation {
        serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("requestId")?.as_str().map(str::to_owned))
            .unwrap_or_default()
    } else {
        String::new()
    };
    // Set once the request is handed to a fresh channel: from then on the host may act on it.
    let forwarded = std::sync::atomic::AtomicBool::new(false);
    // Set once any attached data channel (pooled or fresh) carries the request, so a budget
    // that runs out afterwards is an upstream timeout rather than a pairing timeout.
    let attached = std::sync::atomic::AtomicBool::new(false);
    raw.extend(body);
    // Shared by the pooled attempt and its fresh-channel replay; each WebSocket message is a
    // slice of it rather than a copy.
    let raw = Bytes::from(raw);
    let head = method == Method::HEAD;
    // An outcome-unknown mutation keeps its all-or-nothing answer, so it is never streamed.
    let stream = !mutation && stream_http_enabled();
    let max_response = if path
        .strip_prefix("/api/v1/")
        .is_some_and(reference_chat_http_path)
    {
        REFERENCE_CHAT_RELAY_RESPONSE_MAX
    } else {
        MAX_HTTP_SIZE
    };
    let transfer = async {
        // Only safe methods ride an idle channel: if it turns out to be dead
        // before any response byte arrives, the request is replayed on a fresh
        // channel, which must never repeat a mutation. A long-poll is excluded too: its
        // first byte arrives only when the host has news, so the dead-channel probe would
        // read every quiet poll as a dead channel and send it twice.
        let long_poll = structured_chat_long_poll(&method, path) || agent_control_wait_route(path);
        if matches!(method, Method::GET | Method::HEAD) && !long_poll {
            if let Some((socket, control_generation)) =
                state.take_pooled_data(machine, expected_generation)
            {
                attached.store(true, Ordering::SeqCst);
                // An idle channel can die silently (a NAT drops it): bound the wait for its
                // first response byte, then replay this safe request on a fresh channel.
                match http_round_trip(
                    socket,
                    &raw,
                    head,
                    max_response,
                    Some(POOLED_FIRST_RESPONSE_TIMEOUT),
                    stream,
                )
                .await
                {
                    Ok(RoundTrip::Complete(response, reusable)) => {
                        if let Some(socket) = reusable {
                            state.return_pooled_data(machine, control_generation, socket);
                        }
                        return Ok(response);
                    }
                    Ok(RoundTrip::Streaming(body)) => {
                        return Ok(body.into_response(
                            state,
                            machine,
                            control_generation,
                            None,
                            max_response,
                        ));
                    }
                    Err(RoundTripError::Unanswered) => {}
                    Err(RoundTripError::Failed(status)) => return Err(status),
                }
            }
        }
        let (socket, guard, control_generation) = state
            .open_session_channel_at(machine, expected_generation)
            .await?;
        forwarded.store(true, Ordering::SeqCst);
        attached.store(true, Ordering::SeqCst);
        match http_round_trip(socket, &raw, head, max_response, None, stream).await {
            Ok(RoundTrip::Complete(response, reusable)) => {
                if let Some(socket) = reusable {
                    state.return_pooled_data(machine, control_generation, socket);
                }
                Ok(response)
            }
            Ok(RoundTrip::Streaming(body)) => Ok(body.into_response(
                state,
                machine,
                control_generation,
                Some(guard),
                max_response,
            )),
            Err(RoundTripError::Unanswered) if mutation => {
                Ok(reference_chat_outcome_unknown(&request_id))
            }
            Err(RoundTripError::Unanswered) => Err(StatusCode::BAD_GATEWAY),
            Err(RoundTripError::Failed(_)) if mutation => {
                Ok(reference_chat_outcome_unknown(&request_id))
            }
            Err(RoundTripError::Failed(status)) => Err(status),
        }
    };
    // Machine Git mutations have a 30-second child deadline. Leave time for
    // admission and the final response without relaxing socket write deadlines.
    // A reference-chat mutation may wait behind earlier input for the host's own
    // REFERENCE_SUBMIT_DEADLINE_MS before it types, so its budget covers that wait.
    let budget = if mutation {
        Duration::from_millis(crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS)
            + Duration::from_secs(15)
    } else if let Some(wait) = agent_control_wait_budget(path) {
        wait
    } else if let Some(budget) = structured_chat_budget(&method, path) {
        budget
    } else {
        Duration::from_secs(40)
    };
    match timeout(budget, transfer).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(StatusCode::GATEWAY_TIMEOUT)) => {
            Ok(relay_timeout_response(RELAY_STAGE_DATA_PAIRING_TIMEOUT))
        }
        // The relay's own refusals keep their status but carry the typed machine envelope, so
        // a client can tell "machine offline" from a missing route.
        Ok(Err(status)) => relay_refusal(status).ok_or(status),
        Err(_) if mutation && forwarded.load(Ordering::SeqCst) => {
            Ok(reference_chat_outcome_unknown(&request_id))
        }
        // The budget ran out before a data channel ever carried the request: the machine
        // never attached, which is a pairing timeout, not a slow upstream.
        Err(_) if !attached.load(Ordering::SeqCst) => {
            Ok(relay_timeout_response(RELAY_STAGE_DATA_PAIRING_TIMEOUT))
        }
        Err(_) => Ok(relay_timeout_response(
            RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT,
        )),
    }
}

/// The typed envelope for a status the relay itself produced while reaching a machine, or
/// `None` for a status that needs no explanation.
fn relay_refusal(status: StatusCode) -> Option<Response> {
    let (code, message) = match status {
        StatusCode::NOT_FOUND => ("MACHINE_OFFLINE", "machine is offline"),
        StatusCode::SERVICE_UNAVAILABLE => (
            "RELAY_BUSY",
            "the relay has too many sessions waiting for this machine; retry shortly",
        ),
        StatusCode::GONE => (
            "MACHINE_RECONNECTED",
            "the machine reconnected; retry the request",
        ),
        _ => return None,
    };
    Some(crate::remote::server::machine_error_with_details(
        status,
        code,
        message,
        serde_json::Map::new(),
    ))
}

enum RoundTripError {
    /// The channel failed before any response byte arrived.
    Unanswered,
    Failed(StatusCode),
}

/// What one round trip over a data channel produced.
enum RoundTrip {
    /// The whole response, and the channel back when it can carry another request.
    Complete(Response, Option<WebSocket>),
    /// The final head arrived and its body is still on its way.
    Streaming(StreamingResponse),
}

/// `FERRYX_RELAY_STREAM_HTTP=0` restores fully buffered proxied responses. Read per request.
fn stream_http_enabled() -> bool {
    !std::env::var("FERRYX_RELAY_STREAM_HTTP").is_ok_and(|value| value.trim() == "0")
}

/// Sends one HTTP request over a data channel and reads its response.
///
/// With `stream` set, a response whose body is still arriving once its final head is complete
/// comes back as [`RoundTrip::Streaming`], unless its declared length is at most
/// [`STREAM_MIN_BODY`]. Everything else is read whole, and the channel comes back with it when
/// it can carry another request.
async fn http_round_trip(
    mut socket: WebSocket,
    raw: &Bytes,
    head: bool,
    max_response: usize,
    // When set, an empty response after this long is `Unanswered` (the channel is presumed
    // dead before the host saw the request).
    first_response_timeout: Option<Duration>,
    mut stream: bool,
) -> Result<RoundTrip, RoundTripError> {
    let mut sent = 0;
    while sent < raw.len() {
        let end = (sent + MAX_MESSAGE_SIZE).min(raw.len());
        socket
            .send(Message::Binary(raw.slice(sent..end)))
            .await
            .map_err(|_| RoundTripError::Unanswered)?;
        sent = end;
    }
    let mut response = Vec::new();
    let mut progress = ResponseProgress::default();
    let lost = |response: &Vec<u8>| {
        if response.is_empty() {
            RoundTripError::Unanswered
        } else {
            RoundTripError::Failed(StatusCode::BAD_GATEWAY)
        }
    };
    let first_deadline = first_response_timeout.map(|limit| tokio::time::Instant::now() + limit);
    loop {
        let received = match first_deadline.filter(|_| response.is_empty()) {
            Some(deadline) => match tokio::time::timeout_at(deadline, socket.recv()).await {
                Ok(received) => received,
                Err(_) => return Err(RoundTripError::Unanswered),
            },
            None => socket.recv().await,
        };
        let eof = match received {
            Some(Ok(Message::Binary(bytes))) => {
                response.extend_from_slice(&bytes);
                false
            }
            Some(Ok(Message::Text(text))) => {
                response.extend_from_slice(text.as_bytes());
                false
            }
            Some(Ok(Message::Close(_))) | None => true,
            Some(Ok(_)) => continue,
            Some(Err(_)) => return Err(lost(&response)),
        };
        if response.len() > max_response {
            return Err(RoundTripError::Failed(StatusCode::BAD_GATEWAY));
        }
        if !eof && !progress.may_be_complete(&response, head) {
            // The tracker located the final head and its body is still incomplete.
            if stream
                && !progress.parse_always
                && matches!(
                    progress.body,
                    Some(BodyProgress::Until(_) | BodyProgress::Chunk(_) | BodyProgress::Eof)
                )
            {
                match parse_response_head(&response, head, max_response)
                    .map_err(RoundTripError::Failed)?
                {
                    Some(parsed)
                        if !matches!(
                            parsed.framing,
                            BodyFraming::Length(length) if length <= STREAM_MIN_BODY
                        ) =>
                    {
                        let reusable_len = reusable_response_length(&response, head);
                        return Ok(RoundTrip::Streaming(StreamingResponse {
                            socket,
                            head: parsed,
                            received: response,
                            reusable_len,
                        }));
                    }
                    // A small declared body is read whole so its channel returns to the pool at
                    // once; a head the parser does not accept yet is left to the buffered parse.
                    _ => stream = false,
                }
            }
            continue;
        }
        if let Some(parsed) = parse_http_response_within(&response, head, eof, max_response)
            .map_err(RoundTripError::Failed)?
        {
            let reusable = !eof && response_is_reusable(&response, head);
            return Ok(RoundTrip::Complete(parsed, reusable.then_some(socket)));
        }
        if eof {
            return Err(lost(&response));
        }
        progress.parse_always = true;
    }
}

/// A proxied response whose final head is complete while its body is still arriving on
/// `socket`.
struct StreamingResponse {
    socket: WebSocket,
    head: ResponseHead,
    /// Every wire byte received so far: the head, then the first body bytes.
    received: Vec<u8>,
    /// The exact wire length of the response when its head leaves the channel reusable.
    reusable_len: Option<usize>,
}

impl StreamingResponse {
    /// Answers with the filtered head at once and pumps the body from a task that owns the
    /// channel (and `guard`, a fresh channel's session). The task returns the channel to the
    /// pool only after a clean framing end of a reusable response; an error, an early client
    /// drop, the cap, the deadline or a suspension drops it and aborts the client's body.
    fn into_response(
        self,
        state: &RelayState,
        machine: &str,
        control_generation: u64,
        guard: Option<SessionGuard>,
        max_response: usize,
    ) -> Response {
        let mut suspension = match &guard {
            Some(guard) => state.session_suspension_receiver(&guard.session_id),
            None => state.control_suspension_receiver(control_generation),
        };
        let (tx, rx) = mpsc::channel(STREAM_QUEUE_CHUNKS);
        let complete = Arc::new(AtomicBool::new(false));
        let mut response = filter_response_head(
            self.head.status,
            &self.head.headers,
            Body::from_stream(streamed_body(rx, Arc::clone(&complete))),
        );
        if let BodyFraming::Length(length) = self.head.framing {
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        }
        let state = state.clone();
        let machine = machine.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            match pump_streamed_body(self, &tx, &mut suspension, max_response).await {
                Ok(reusable) => {
                    if let Some(socket) = reusable {
                        state.return_pooled_data(&machine, control_generation, socket);
                    }
                    // Before the sender drops: the body ends cleanly only once this is set.
                    complete.store(true, Ordering::Release);
                }
                Err(reason) => tracing::warn!(
                    stage = "upstream_body_transfer",
                    %machine,
                    reason,
                    "relay aborted a streamed host response body"
                ),
            }
        });
        response
    }
}

/// The client side of a streamed body: the pump's pieces, then a clean end only when the pump
/// marked the body complete. Any other end is an error, so the client's HTTP stack aborts the
/// response instead of presenting a truncated body as whole.
fn streamed_body(
    rx: mpsc::Receiver<Bytes>,
    complete: Arc<AtomicBool>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    futures_util::stream::unfold(Some(rx), move |rx| {
        let complete = Arc::clone(&complete);
        async move {
            let mut rx = rx?;
            match rx.recv().await {
                Some(piece) => Some((Ok(piece), Some(rx))),
                None if complete.load(Ordering::Acquire) => None,
                None => Some((
                    Err(std::io::Error::other(
                        "the relay aborted the host's response body",
                    )),
                    None,
                )),
            }
        }
    })
}

/// Decodes a streamed body off its channel into `tx`. Returns the channel when the body ended
/// cleanly and the channel can carry another request.
async fn pump_streamed_body(
    streaming: StreamingResponse,
    tx: &mpsc::Sender<Bytes>,
    suspension: &mut watch::Receiver<Option<String>>,
    max_response: usize,
) -> Result<Option<WebSocket>, &'static str> {
    let StreamingResponse {
        mut socket,
        head,
        received,
        reusable_len,
    } = streaming;
    let mut decoder = BodyDecoder::new(head.framing, max_response);
    let mut wire = received.len();
    let mut pending = Bytes::from(received).slice(head.body_start..);
    let deadline = tokio::time::Instant::now() + STREAMED_BODY_DEADLINE;
    let mut eof = false;
    loop {
        let mut pieces = Vec::new();
        let consumed = decoder
            .decode(&pending, |range| pieces.push(pending.slice(range)))
            .map_err(|_| "malformed body framing")?;
        pending = pending.slice(consumed..);
        for piece in pieces {
            send_body_piece(tx, piece, suspension, deadline).await?;
        }
        if decoder.finished(eof) {
            return Ok((!eof && reusable_len == Some(wire)).then_some(socket));
        }
        if eof {
            return Err("the host closed the channel mid-body");
        }
        let message = tokio::select! {
            biased;
            () = tx.closed() => return Err("the client dropped the body"),
            _ = next_suspension_reason(suspension) => return Err(STREAMED_BODY_SUSPENDED),
            () = tokio::time::sleep_until(deadline) => return Err(STREAMED_BODY_DEADLINE_PASSED),
            message = timeout(TRANSFER_TIMEOUT, socket.recv()) => {
                message.map_err(|_| "the host made no progress")?
            }
        };
        let bytes = match message {
            Some(Ok(Message::Binary(bytes))) => bytes,
            Some(Ok(Message::Text(text))) => Bytes::copy_from_slice(text.as_bytes()),
            Some(Ok(Message::Close(_))) | None => {
                eof = true;
                Bytes::new()
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) => return Err("the host channel failed"),
        };
        wire += bytes.len();
        if wire > max_response {
            return Err("the response passed the relay cap");
        }
        pending = if pending.is_empty() {
            bytes
        } else {
            Bytes::from([&pending[..], &bytes[..]].concat())
        };
    }
}

const STREAMED_BODY_SUSPENDED: &str = "the session was suspended";
const STREAMED_BODY_DEADLINE_PASSED: &str = "the streamed body deadline passed";

/// Queues one decoded piece for the client in parts of at most [`STREAM_CHUNK_MAX`]. A client
/// that leaves the queue full for [`TRANSFER_TIMEOUT`] ends the body, so it cannot pin the
/// channel; a suspension or the body `deadline` ends it while it waits on the queue, too.
async fn send_body_piece(
    tx: &mpsc::Sender<Bytes>,
    mut piece: Bytes,
    suspension: &mut watch::Receiver<Option<String>>,
    deadline: tokio::time::Instant,
) -> Result<(), &'static str> {
    while !piece.is_empty() {
        let part = piece.split_to(piece.len().min(STREAM_CHUNK_MAX));
        tokio::select! {
            biased;
            _ = next_suspension_reason(suspension) => return Err(STREAMED_BODY_SUSPENDED),
            () = tokio::time::sleep_until(deadline) => return Err(STREAMED_BODY_DEADLINE_PASSED),
            sent = timeout(TRANSFER_TIMEOUT, tx.send(part)) => match sent {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err("the client dropped the body"),
                Err(_) => return Err("the client stopped reading"),
            },
        }
    }
    Ok(())
}

/// Tracks how far a buffered HTTP/1.1 response has been framed, so a response that arrives
/// in many WebSocket messages is scanned once instead of re-parsed from its first byte on
/// every message (quadratic in the response size).
///
/// It only decides when a full parse can succeed: `parse_http_response_within` stays the one
/// parser, and anything this tracker does not understand is handed to it at once.
#[derive(Default)]
struct ResponseProgress {
    /// Start of the header block being looked for, past any informational responses.
    block: usize,
    /// Offset the search for that block's end resumes from.
    scanned: usize,
    informational: usize,
    body: Option<BodyProgress>,
    /// Set once the parser disagreed with the tracker: every message is parsed from then on.
    parse_always: bool,
}

#[derive(Clone, Copy)]
enum BodyProgress {
    /// The header block ends the response.
    Done,
    /// Complete once the buffer reaches this offset.
    Until(usize),
    /// Chunked; the next chunk-size line starts at this offset.
    Chunk(usize),
    /// Delimited by the channel closing.
    Eof,
}

enum Framing {
    Informational,
    Empty,
    Length(usize),
    Chunked,
    UntilEof,
}

fn find_from(raw: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    raw.get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// How the response whose header block is `block` is delimited, or `None` when the parser
/// should judge it (it rejects what this cannot classify).
fn response_framing(block: &[u8], head: bool) -> Option<Framing> {
    let text = std::str::from_utf8(block).ok()?;
    let mut lines = text.split("\r\n");
    let mut status_line = lines.next()?.split_whitespace();
    status_line.next()?;
    let status: u16 = status_line.next()?.parse().ok()?;
    if status == 101 {
        return None;
    }
    if (100..200).contains(&status) {
        return Some(Framing::Informational);
    }
    if head || status == 204 || status == 304 {
        return Some(Framing::Empty);
    }
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if !value.eq_ignore_ascii_case("chunked") {
                return None;
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") && length.is_none() {
            length = Some(value.parse().ok()?);
        }
    }
    Some(if chunked {
        Framing::Chunked
    } else if let Some(length) = length {
        Framing::Length(length)
    } else {
        Framing::UntilEof
    })
}

impl ResponseProgress {
    /// False only while `raw` is provably not yet one complete response; true means a full
    /// parse is worth running.
    fn may_be_complete(&mut self, raw: &[u8], head: bool) -> bool {
        if self.parse_always {
            return true;
        }
        loop {
            match self.body {
                None => {
                    let Some(at) = find_from(raw, self.scanned.max(self.block), b"\r\n\r\n") else {
                        self.scanned = raw.len().saturating_sub(3).max(self.block);
                        return false;
                    };
                    let end = at + 4;
                    match response_framing(&raw[self.block..at], head) {
                        Some(Framing::Informational) => {
                            self.informational += 1;
                            if self.informational > MAX_INFORMATIONAL_RESPONSES {
                                return true;
                            }
                            self.block = end;
                            self.scanned = end;
                        }
                        Some(Framing::Empty) => self.body = Some(BodyProgress::Done),
                        Some(Framing::Length(length)) => match end.checked_add(length) {
                            Some(until) => self.body = Some(BodyProgress::Until(until)),
                            None => return true,
                        },
                        Some(Framing::Chunked) => self.body = Some(BodyProgress::Chunk(end)),
                        Some(Framing::UntilEof) => self.body = Some(BodyProgress::Eof),
                        None => return true,
                    }
                }
                Some(BodyProgress::Done) => return true,
                Some(BodyProgress::Until(until)) => return raw.len() >= until,
                Some(BodyProgress::Eof) => return false,
                Some(BodyProgress::Chunk(mut at)) => loop {
                    let Some(line) = find_from(raw, at, b"\r\n") else {
                        self.body = Some(BodyProgress::Chunk(at));
                        return false;
                    };
                    let Some(size) = std::str::from_utf8(&raw[at..line])
                        .ok()
                        .and_then(|line| line.split(';').next())
                        .and_then(|size| usize::from_str_radix(size, 16).ok())
                    else {
                        return true;
                    };
                    let data = line + 2;
                    if size == 0 {
                        // The last chunk is followed by optional trailers and an empty line.
                        self.body = Some(BodyProgress::Chunk(at));
                        return raw[data..].starts_with(b"\r\n")
                            || find_from(raw, data, b"\r\n\r\n").is_some();
                    }
                    let Some(next) = data.checked_add(size).and_then(|end| end.checked_add(2))
                    else {
                        return true;
                    };
                    if raw.len() < next {
                        self.body = Some(BodyProgress::Chunk(at));
                        return false;
                    }
                    at = next;
                },
            }
        }
    }
}

/// True only when `raw` is exactly one complete HTTP/1.1 keep-alive response
/// whose length is fixed by its headers, so no stray bytes stay on the channel.
fn response_is_reusable(raw: &[u8], head: bool) -> bool {
    reusable_response_length(raw, head) == Some(raw.len())
}

/// The wire length of the response that starts `raw` when it is an HTTP/1.1 keep-alive response
/// whose length is fixed by its headers, or `None` when its channel must not carry another one.
fn reusable_response_length(raw: &[u8], head: bool) -> Option<usize> {
    let end = raw.windows(4).position(|b| b == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let mut status_line = lines.next().unwrap_or_default().split_whitespace();
    if status_line.next() != Some("HTTP/1.1") {
        return None;
    }
    let status = status_line.next()?.parse::<u16>().ok()?;
    if (100..200).contains(&status) {
        return None;
    }
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("connection")
            && value
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("close"))
        {
            return None;
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length") {
            let n = value.parse::<usize>().ok()?;
            if length.replace(n).is_some() {
                return None;
            }
        }
    }
    let body = if head || status == 204 || status == 304 {
        0
    } else {
        length?
    };
    Some(end + 4 + body)
}

/// Decode HTTP framing independently of WebSocket message boundaries.
#[cfg(test)]
fn parse_http_response(raw: &[u8], head: bool, eof: bool) -> Result<Option<Response>, StatusCode> {
    parse_http_response_within(raw, head, eof, MAX_HTTP_SIZE)
}

/// Decode HTTP framing with an explicit body bound (see REFERENCE_CHAT_RELAY_RESPONSE_MAX).
fn parse_http_response_within(
    raw: &[u8],
    head: bool,
    eof: bool,
    max_body: usize,
) -> Result<Option<Response>, StatusCode> {
    let Some(parsed) = parse_response_head(raw, head, max_body)? else {
        return Ok(None);
    };
    let data = &raw[parsed.body_start..];
    let mut decoder = BodyDecoder::new(parsed.framing, max_body);
    let mut body = Vec::new();
    decoder.decode(data, |range| body.extend_from_slice(&data[range]))?;
    if !decoder.finished(eof) {
        return Ok(None);
    }
    Ok(Some(filter_response_head(
        parsed.status,
        &parsed.headers,
        Body::from(body),
    )))
}

/// The final (non-informational) head of a host response.
struct ResponseHead {
    status: StatusCode,
    /// The host's headers, before [`filter_response_head`].
    headers: HeaderMap,
    /// Offset of the first body byte, past any informational responses.
    body_start: usize,
    framing: BodyFraming,
}

/// How a response body is delimited on the wire.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BodyFraming {
    Empty,
    Length(usize),
    Chunked,
    UntilEof,
}

/// Parses the final response head at the start of `raw`, or `None` while it is incomplete.
fn parse_response_head(
    raw: &[u8],
    head: bool,
    max_body: usize,
) -> Result<Option<ResponseHead>, StatusCode> {
    let bad = StatusCode::BAD_GATEWAY;
    // Informational (1xx) blocks precede the final response. Skip them iteratively, and
    // refuse a host that sends more than a handful: each one used to be a recursive call.
    let mut start = 0;
    let mut informational = 0usize;
    let (end, mut lines, status) = loop {
        let Some(end) = find_from(raw, start, b"\r\n\r\n") else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&raw[start..end]).map_err(|_| bad)?;
        let mut lines = text.split("\r\n");
        let mut status_line = lines.next().ok_or(bad)?.split_whitespace();
        if !matches!(status_line.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
            return Err(bad);
        }
        let status = StatusCode::from_u16(status_line.next().ok_or(bad)?.parse().map_err(|_| bad)?)
            .map_err(|_| bad)?;
        if !status.is_informational() {
            break (end, lines, status);
        }
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return Err(bad);
        }
        informational += 1;
        if informational > MAX_INFORMATIONAL_RESPONSES {
            return Err(bad);
        }
        start = end + 4;
    };
    let mut headers = HeaderMap::new();
    for line in lines.by_ref() {
        let (name, value) = line.split_once(':').ok_or(bad)?;
        headers.append(
            name.parse::<axum::http::HeaderName>().map_err(|_| bad)?,
            value.trim().parse().map_err(|_| bad)?,
        );
    }
    let framing = if head || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED
    {
        BodyFraming::Empty
    } else if let Some(encoding) = headers.get("transfer-encoding") {
        // Coding names are case-insensitive. Only plain chunked is accepted: the relay cannot
        // undo another transfer coding, and stripping the hop header would leave the client
        // with bytes it cannot decode.
        let encoding = encoding.to_str().map_err(|_| bad)?;
        let mut codings = encoding.split(',').map(str::trim);
        if !(codings
            .next()
            .is_some_and(|coding| coding.eq_ignore_ascii_case("chunked"))
            && codings.next().is_none())
        {
            return Err(bad);
        }
        BodyFraming::Chunked
    } else if let Some(length) = headers.get("content-length") {
        let length: usize = length.to_str().map_err(|_| bad)?.parse().map_err(|_| bad)?;
        if length > max_body {
            return Err(bad);
        }
        BodyFraming::Length(length)
    } else {
        BodyFraming::UntilEof
    };
    Ok(Some(ResponseHead {
        status,
        headers,
        body_start: end + 4,
        framing,
    }))
}

/// Incremental HTTP/1.1 body decoder shared by buffered and streamed responses. Each call
/// emits the payload ranges of its input that are complete, and reports how much input it
/// consumed; an incomplete chunk-size line or trailer section stays unconsumed.
struct BodyDecoder {
    state: BodyState,
    /// Largest accepted chunk size.
    max_chunk: usize,
}

#[derive(Clone, Copy)]
enum BodyState {
    Length(usize),
    ChunkSize,
    ChunkData(usize),
    ChunkEnd,
    Trailers,
    UntilEof,
    Done,
}

impl BodyDecoder {
    fn new(framing: BodyFraming, max_chunk: usize) -> Self {
        let state = match framing {
            BodyFraming::Empty | BodyFraming::Length(0) => BodyState::Done,
            BodyFraming::Length(length) => BodyState::Length(length),
            BodyFraming::Chunked => BodyState::ChunkSize,
            BodyFraming::UntilEof => BodyState::UntilEof,
        };
        Self { state, max_chunk }
    }

    /// True once the body has ended; a body delimited by the channel closing ends at `eof`.
    fn finished(&self, eof: bool) -> bool {
        match self.state {
            BodyState::Done => true,
            BodyState::UntilEof => eof,
            _ => false,
        }
    }

    fn decode(
        &mut self,
        input: &[u8],
        mut emit: impl FnMut(std::ops::Range<usize>),
    ) -> Result<usize, StatusCode> {
        let bad = StatusCode::BAD_GATEWAY;
        let mut at = 0;
        loop {
            match self.state {
                BodyState::Done => return Ok(at),
                BodyState::UntilEof => {
                    if at < input.len() {
                        emit(at..input.len());
                    }
                    return Ok(input.len());
                }
                BodyState::Length(remaining) | BodyState::ChunkData(remaining) => {
                    let take = remaining.min(input.len() - at);
                    if take > 0 {
                        emit(at..at + take);
                    }
                    at += take;
                    let left = remaining - take;
                    let chunked = matches!(self.state, BodyState::ChunkData(_));
                    self.state = match (chunked, left) {
                        (false, 0) => BodyState::Done,
                        (false, left) => BodyState::Length(left),
                        (true, 0) => BodyState::ChunkEnd,
                        (true, left) => BodyState::ChunkData(left),
                    };
                    if left > 0 {
                        return Ok(at);
                    }
                }
                BodyState::ChunkEnd => {
                    let Some(crlf) = input.get(at..at + 2) else {
                        return Ok(at);
                    };
                    if crlf != b"\r\n" {
                        return Err(bad);
                    }
                    at += 2;
                    self.state = BodyState::ChunkSize;
                }
                BodyState::ChunkSize => {
                    let Some(end) = find_from(input, at, b"\r\n") else {
                        return Ok(at);
                    };
                    let size = std::str::from_utf8(&input[at..end])
                        .map_err(|_| bad)?
                        .split(';')
                        .next()
                        .ok_or(bad)?;
                    let size = usize::from_str_radix(size, 16).map_err(|_| bad)?;
                    if size > self.max_chunk {
                        return Err(bad);
                    }
                    at = end + 2;
                    self.state = if size == 0 {
                        BodyState::Trailers
                    } else {
                        BodyState::ChunkData(size)
                    };
                }
                BodyState::Trailers => {
                    // The last chunk is followed by optional trailers and an empty line.
                    if input[at..].starts_with(b"\r\n") {
                        at += 2;
                    } else if let Some(end) = find_from(input, at, b"\r\n\r\n") {
                        at = end + 4;
                    } else {
                        return Ok(at);
                    }
                    self.state = BodyState::Done;
                }
            }
        }
    }
}

/// The client-facing head of a host response, shared by buffered and streamed responses:
/// hop-by-hop headers and the host's length are dropped, and the relay's cache, sniffing and
/// content-type guards are applied.
fn filter_response_head(status: StatusCode, upstream: &HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    for (name, value) in upstream {
        if name != "content-length" && !hop_header(name.as_str(), upstream) {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.remove("clear-site-data");
    headers.remove("set-cookie");
    headers.remove("service-worker-allowed");
    if headers.get_all("content-type").iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.to_ascii_lowercase().contains("text/html"))
    }) {
        headers.insert("content-type", "text/plain".parse().unwrap());
    }
    headers.insert(
        "content-security-policy",
        "default-src 'none'".parse().unwrap(),
    );
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    response
}

fn apply_cors_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Authorization, Content-Type, X-Device-Name, X-Requested-With, Accept, X-Ferryx-Client-Build",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(RELAY_EXPOSED_HEADERS),
    );
}

async fn relay_cors_middleware(request: Request<Body>, next: axum::middleware::Next) -> Response {
    if request.method() == Method::OPTIONS {
        let mut response = StatusCode::OK.into_response();
        apply_cors_headers(response.headers_mut());
        return response;
    }

    let mut response = next.run(request).await;
    apply_cors_headers(response.headers_mut());
    response
}

/// Builds the Axum router exposing the three tunnel endpoints.
pub fn relay_router(state: RelayState) -> Router {
    relay_router_with_grant_key(state, None)
}

/// The relay operator pins the account service's Ed25519 public key here; `None` keeps the grant
/// route closed even if the route itself is reachable. When `account_state` is present, the
/// account HTTP service is embedded into the same relay router.
pub fn relay_router_with_account(
    state: RelayState,
    account_public_key: Option<String>,
    account_state: Option<Arc<crate::account::service::AccountState>>,
) -> Router {
    if let Some(ref account) = account_state {
        state.set_account_state(account.clone());
    } else {
        state.clear_account_state();
    }
    let grant_gate = crate::remote::account_grants::GrantGate {
        account_public_key,
        delivery: state.clone(),
    };
    let mut router = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/api/v1/pair/exchange", post(pair_exchange_handler))
        .route("/api/v1/attach/session", post(attach_session_handler))
        .route(
            "/host/{machine_id}/api/v1/socket-ticket",
            post(socket_ticket_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/events",
            get(browser_events_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/terminal/{terminal_id}",
            get(browser_terminal_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/browser/sessions",
            get(browser_sessions_http_handler).post(browser_sessions_http_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/browser/command",
            post(browser_command_http_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/browser/identify",
            get(browser_identify_http_handler),
        )
        // Static, so it wins over the screencast's `{browser_id}` and reaches the HTTP forwarder.
        .route(
            "/host/{machine_id}/api/v1/browser/engine",
            get(host_browser_engine_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/browser/{browser_id}",
            get(browser_screencast_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/terminal/preferences",
            get(terminal_preferences_handler),
        )
        .route(
            "/host/{machine_id}/api/v1/workspace/dag",
            get(dag_stream_handler),
        )
        .route("/host/{machine_id}/api/v1/{*path}", any(host_http_handler))
        .route("/tunnel/control", get(control_handler))
        .route("/tunnel/data/{session_id}", get(data_handler))
        .route("/tunnel/client/{session_id}", get(client_handler))
        .route("/tunnel/opaque/{session_id}", get(opaque_handler))
        .route("/install.sh", get(install_script_handler))
        .route("/install.ps1", get(install_ps1_handler))
        .route("/download/version", get(download_version_handler))
        .route("/download/{artifact}", get(download_cli_artifact_handler))
        .fallback(axum::routing::get(
            crate::remote::server::serve_static_or_index,
        ))
        .with_state(state)
        .merge(crate::remote::account_grants::grant_gate_router(grant_gate));

    if let Some(account) = account_state {
        router = router.merge(crate::account::service::router(account));
    }

    // Applied last on purpose: `Router::layer` only wraps the routes that exist at
    // the moment it is called, so layering before the account and grant routers are
    // merged leaves their preflights unanswered and their responses without CORS
    // headers. That blocks every account call from the desktop app (origin
    // `tauri://localhost`) and from the remote client the app serves.
    router.layer(axum::middleware::from_fn(relay_cors_middleware))
}

/// Back-compat wrapper: relay-only router with no embedded account service.
pub fn relay_router_with_grant_key(
    state: RelayState,
    account_public_key: Option<String>,
) -> Router {
    relay_router_with_account(state, account_public_key, None)
}

/// Liveness probe for load balancers and the public status page.
///
/// Side-effect free and unauthenticated. `role` tells a failover pool which host it reached:
/// `primary` serves a writable account store, `standby` a read-only replica, and `relay` has
/// no embedded account service.
async fn healthz_handler(State(state): State<RelayState>) -> Response {
    // `is_read_only` touches the filesystem: run it off the async worker and without holding
    // the account-state lock every `/host/...` request also takes.
    let role = match state.account_state() {
        Some(account) => match crate::ipc::run_blocking(move || Ok(account.is_read_only())).await {
            Ok(true) => "standby",
            Ok(false) => "primary",
            Err(error) => {
                tracing::warn!(%error, "healthz could not read the account store role");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
        None => "relay",
    };
    let mut response = Json(serde_json::json!({ "ok": true, "role": role })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Spawns the background task that periodically evicts sessions which
/// never paired within [`SESSION_PAIRING_TIMEOUT`].
pub fn spawn_session_reaper(state: RelayState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SESSION_SWEEP_INTERVAL).await;
            state.sweep_expired_sessions();
        }
    });
}

/// Spawns the background task that ends remote access for account owners whose grace
/// period has ended.
///
/// Only a commercial relay that serves an account service enforces suspension, and only
/// against machines enrolled with that account: every other deployment is a no-op. The task
/// closes relay streams; it never touches a daemon process, a PTY or a stored record.
pub fn spawn_suspension_sweeper(state: RelayState) -> tokio::task::JoinHandle<()> {
    spawn_suspension_sweeper_with_interval(state, SUSPENSION_SWEEP_INTERVAL)
}

fn spawn_suspension_sweeper_with_interval(
    state: RelayState,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let now = crate::account::billing::routes::billing_now();
            match state.sweep_suspended_owners(now).await {
                Ok(sweep) if sweep.stopped_owners > 0 => tracing::warn!(
                    owners = sweep.stopped_owners,
                    sessions = sweep.closed_sessions,
                    controls = sweep.closed_controls,
                    "remote access stopped for owners past their grace period"
                ),
                Ok(_) => {}
                Err(error) => tracing::error!(
                    code = error.code,
                    message = %error.message,
                    "suspension sweep failed; the next tick retries"
                ),
            }
        }
    })
}

/// Outcome of one suspension pass, for the caller's log line and for tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SuspensionSweep {
    /// Distinct owners found to be `Stopped` at the injected clock.
    pub stopped_owners: usize,
    /// Live relay sessions whose browser and daemon halves were ended.
    pub closed_sessions: usize,
    /// Live control tunnels that were ended.
    pub closed_controls: usize,
}

/// The account machines whose relay streams must end, with the owners behind them.
#[derive(Debug, Default, Clone)]
struct SuspensionTargets {
    owners: HashSet<String>,
    machines: HashSet<String>,
}

/// Blocking half of [`RelayState::sweep_suspended_owners`]: resolves every candidate machine
/// to its account record, evaluates each distinct owner once at `now`, and returns the
/// machines owned by an owner whose grace period has ended.
///
/// A store read error is never defaulted to healthy, but it also does not abort the pass: the
/// failing machine or owner is logged and retried on the next tick while every other owner is
/// still enforced.
fn suspension_targets(
    account: &crate::account::service::AccountState,
    candidates: &[String],
    now: u64,
) -> Result<SuspensionTargets, crate::account::service::ApiError> {
    Ok(suspension_targets_with(
        candidates,
        |machine_id| {
            crate::account::service::try_enrolled_machine_by_id(account, machine_id)
                .map(|record| record.map(|record| (record.machine_id, record.owner_user_id)))
        },
        |owner_user_id| {
            crate::account::billing::routes::entitlement_for_user(account, owner_user_id, now).map(
                |entitlement| {
                    entitlement.status
                        == crate::account::billing::entitlement::EntitlementStatus::Stopped
                },
            )
        },
    ))
}

/// [`suspension_targets`] over injected reads: `machine` resolves a candidate to its
/// `(machine_id, owner_user_id)`, `stopped` evaluates one owner.
fn suspension_targets_with(
    candidates: &[String],
    machine: impl Fn(&str) -> Result<Option<(String, String)>, crate::account::service::ApiError>,
    stopped: impl Fn(&str) -> Result<bool, crate::account::service::ApiError>,
) -> SuspensionTargets {
    let mut owned: Vec<(String, String)> = Vec::new();
    for machine_id in candidates {
        match machine(machine_id) {
            Ok(Some(record)) => owned.push(record),
            // A machine that never enrolled with this account is outside billing, so the
            // operator-token path stays exactly as it was.
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(
                    %machine_id,
                    code = error.code,
                    message = %error.message,
                    "suspension sweep could not read a machine; the next tick retries it"
                );
                continue;
            }
        }
    }

    let mut evaluated: HashSet<String> = HashSet::new();
    let mut targets = SuspensionTargets::default();
    for (machine_id, owner_user_id) in owned {
        if evaluated.insert(owner_user_id.clone()) {
            match stopped(&owner_user_id) {
                Ok(true) => {
                    targets.owners.insert(owner_user_id.clone());
                }
                Ok(false) => {}
                Err(error) => tracing::error!(
                    %owner_user_id,
                    code = error.code,
                    message = %error.message,
                    "suspension sweep could not evaluate an owner; the next tick retries it"
                ),
            }
        }
        if targets.owners.contains(&owner_user_id) {
            targets.machines.insert(machine_id);
        }
    }
    targets
}

impl RelayState {
    /// Every machine that currently holds a live control tunnel or relay session.
    fn suspension_candidates(&self) -> Vec<String> {
        let mut candidates: HashSet<String> =
            self.inner.control_channels.lock().keys().cloned().collect();
        candidates.extend(
            self.inner
                .pending_sessions
                .lock()
                .values()
                .map(|entry| entry.owner.clone()),
        );
        candidates.into_iter().collect()
    }

    /// One suspension pass over every account machine that currently holds a live control
    /// tunnel or relay session: owners evaluated at `now` are `Stopped`, so their sessions
    /// and control tunnels end with [`SUSPENSION_REASON`] and the stop is persisted through
    /// the billing store.
    ///
    /// `now` is the billing clock ([`crate::account::billing::routes::billing_now`] in
    /// production): the grace deadline is decided by it, so it is a parameter rather than an
    /// ambient read. Account I/O is synchronous, so it runs on a blocking thread; no relay
    /// lock is held across it, and no socket is written to while a map is locked.
    async fn sweep_suspended_owners(
        &self,
        now: u64,
    ) -> Result<SuspensionSweep, crate::account::service::ApiError> {
        let Some(account) = self.account_state() else {
            return Ok(SuspensionSweep::default());
        };
        if !account.deployment_mode.is_billing_enabled() {
            return Ok(SuspensionSweep::default());
        }
        let candidates = self.suspension_candidates();
        if candidates.is_empty() {
            return Ok(SuspensionSweep::default());
        }
        let account_for_evaluation = Arc::clone(&account);
        let targets = crate::ipc::run_blocking(move || {
            Ok(suspension_targets(
                &account_for_evaluation,
                &candidates,
                now,
            ))
        })
        .await
        .map_err(|error| crate::account::service::ApiError::internal(error.to_string()))??;
        if targets.machines.is_empty() {
            return Ok(SuspensionSweep {
                stopped_owners: targets.owners.len(),
                ..SuspensionSweep::default()
            });
        }

        // One control tunnel may be registered under its machine id and under an alias.
        // Both keys share a generation, so matching on the generation ends exactly one
        // tunnel once, whichever name the account store knows the machine by.
        let (stopped_generations, stopped_keys): (HashSet<u64>, HashSet<String>) = {
            let channels = self.inner.control_channels.lock();
            let generations: HashSet<u64> = channels
                .iter()
                .filter(|(key, _)| targets.machines.contains(*key))
                .map(|(_, channel)| channel.generation)
                .collect();
            // A session outlives its control tunnel, so the stopped machines themselves are
            // keys too: matching only on live channel names would leave a session that was
            // already paired running with no control tunnel left to close.
            let mut keys: HashSet<String> = targets.machines.clone();
            keys.extend(
                channels
                    .iter()
                    .filter(|(key, channel)| {
                        targets.machines.contains(*key) || generations.contains(&channel.generation)
                    })
                    .map(|(key, _)| key.clone()),
            );
            (generations, keys)
        };

        let suspended_sessions: Vec<(String, SuspensionSignal)> = self
            .inner
            .pending_sessions
            .lock()
            .iter()
            .filter(|(_, entry)| stopped_keys.contains(&entry.owner))
            .map(|(session_id, entry)| (session_id.clone(), Arc::clone(&entry.suspension)))
            .collect();
        let suspended_controls: Vec<SuspensionSignal> = {
            let signals = self.inner.control_suspensions.lock();
            stopped_generations
                .iter()
                .filter_map(|generation| signals.get(generation).cloned())
                .collect()
        };

        // Arm outside every lock: waking a splice task must never run while a relay map is
        // locked.
        for (session_id, signal) in &suspended_sessions {
            tracing::warn!(
                %session_id,
                reason = SUSPENSION_REASON,
                "closing relay session of a stopped account owner"
            );
            signal.send_replace(Some(SUSPENSION_REASON.to_string()));
        }
        for signal in &suspended_controls {
            signal.send_replace(Some(SUSPENSION_REASON.to_string()));
        }

        Ok(SuspensionSweep {
            stopped_owners: targets.owners.len(),
            closed_sessions: suspended_sessions.len(),
            closed_controls: suspended_controls.len(),
        })
    }
}

async fn install_script_handler() -> impl axum::response::IntoResponse {
    let script = include_str!("../../../scripts/install.sh");
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/x-shellscript; charset=utf-8",
        )],
        script,
    )
}

async fn install_ps1_handler() -> impl axum::response::IntoResponse {
    let script = include_str!("../../../scripts/install.ps1");
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        script,
    )
}

/// Artifact names the unauthenticated `/download/{artifact}` route may serve.
///
/// The relay proxy is reachable without authentication, so an open filename
/// lookup would turn the download route into a file-read oracle for anything
/// sitting in the staging directories. Only published `ferryx-cli` artifacts
/// are addressable.
fn is_downloadable_artifact(artifact: &str) -> bool {
    if matches!(artifact, "SHA256SUMS" | "SHA256SUMS.txt") {
        return true;
    }
    let artifact = artifact.strip_suffix(".sha256").unwrap_or(artifact);
    matches!(
        artifact,
        "ferryx-cli"
            | "ferryx-cli-linux-amd64"
            | "ferryx-cli-linux-amd64.tar.gz"
            | "ferryx-cli-linux-arm64"
            | "ferryx-cli-darwin-arm64"
            | "ferryx-cli-darwin-arm64.tar.gz"
            | "ferryx-cli-darwin-amd64"
            | "ferryx-cli-darwin-amd64.tar.gz"
            | "ferryx-cli-darwin-universal"
            | "ferryx-cli-windows-amd64.exe"
    )
}

/// Directories the relay may serve `ferryx-cli` artifacts from before redirecting to the
/// latest GitHub release: only an operator-staged `FERRYX_DOWNLOADS_DIR`.
///
/// The relay used to also look in `~/.ferryx/downloads`, `~/bin` and `/usr/local/bin`. Those
/// hold whatever CLI was once copied onto the relay host (often the host's own install), so the
/// route kept serving a months-old `ferryx-cli` without `up` or `--version` long after newer
/// releases shipped, and the installer's SHA256SUMS check rejected it anyway. The release is the
/// source of truth; a local copy is opt-in.
fn download_candidate_dirs(downloads_dir: Option<std::ffi::OsString>) -> Vec<std::path::PathBuf> {
    downloads_dir
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .into_iter()
        .collect()
}

async fn download_cli_artifact_handler(
    axum::extract::Path(artifact): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<DownloadQuery>,
) -> axum::response::Response {
    download_cli_artifact_with_version(
        &artifact,
        query.version.as_deref(),
        download_candidate_dirs(std::env::var_os("FERRYX_DOWNLOADS_DIR")),
    )
    .await
}

#[derive(Default, Deserialize)]
struct DownloadQuery {
    version: Option<String>,
}

fn valid_download_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

async fn staged_download_version(dir: &std::path::Path) -> Option<String> {
    let value = tokio::fs::read_to_string(dir.join("VERSION")).await.ok()?;
    let value = value.trim();
    valid_download_version(value).then(|| value.to_string())
}

async fn download_version_from_dirs(
    dirs: Vec<std::path::PathBuf>,
) -> axum::Json<serde_json::Value> {
    let mut staged = None;
    for dir in dirs {
        staged = staged_download_version(&dir).await;
        if staged.is_some() {
            break;
        }
    }
    axum::Json(serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "staged": staged}))
}

async fn download_version_handler() -> axum::Json<serde_json::Value> {
    download_version_from_dirs(download_candidate_dirs(std::env::var_os(
        "FERRYX_DOWNLOADS_DIR",
    )))
    .await
}

/// Digests of staged artifacts keyed by path, size and modification time. The download routes are
/// unauthenticated, so a staged binary is hashed once per version of the file, never per request:
/// re-reading tens of megabytes on every `.sha256` or `SHA256SUMS` hit would let anyone keep
/// the relay's disk and CPU busy.
/// Cached digest of one staged artifact: the size and modification time it was computed for.
type StagedDigest = (u64, std::time::SystemTime, String);

static STAGED_DIGESTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, StagedDigest>>,
> = std::sync::LazyLock::new(Default::default);

/// The `<sha256>  <artifact>` line a staged `SHA256SUMS` already carries for `artifact`.
async fn staged_inventory_line(dir: &std::path::Path, artifact: &str) -> Option<String> {
    for name in ["SHA256SUMS", "SHA256SUMS.txt"] {
        let Ok(text) = tokio::fs::read_to_string(dir.join(name)).await else {
            continue;
        };
        let line = text.lines().find(|line| {
            let mut fields = line.split_whitespace();
            fields.next().is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
            }) && fields.next().map(|file| file.trim_start_matches('*')) == Some(artifact)
        });
        if let Some(line) = line {
            return Some(format!("{}\n", line.trim_end()));
        }
    }
    None
}

// Hash large artifacts incrementally without blocking the async runtime, once per file version.
async fn staged_artifact_checksum(
    dir: &std::path::Path,
    artifact: &str,
) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;
    let path = dir.join(artifact);
    let metadata = tokio::fs::symlink_metadata(&path).await?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular artifact",
        ));
    }
    let size = metadata.len();
    let modified = metadata.modified()?;
    if let Some((cached_size, cached_modified, digest)) = STAGED_DIGESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&path)
        .cloned()
    {
        if cached_size == size && cached_modified == modified {
            return Ok(format!("{digest}  {artifact}\n"));
        }
    }
    let mut file = tokio::fs::File::open(&path).await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let digest = format!("{:x}", hash.finalize());
    STAGED_DIGESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path, (size, modified, digest.clone()));
    Ok(format!("{digest}  {artifact}\n"))
}

/// Internal artifact download implementation searching caller-provided candidate directories.
#[cfg(test)]
async fn download_cli_artifact_from_candidate_dirs(
    artifact: &str,
    candidate_dirs: impl IntoIterator<Item = std::path::PathBuf>,
) -> axum::response::Response {
    download_cli_artifact_with_version(artifact, None, candidate_dirs).await
}

async fn download_cli_artifact_with_version(
    artifact: &str,
    version: Option<&str>,
    candidate_dirs: impl IntoIterator<Item = std::path::PathBuf>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if version.is_some_and(|value| !valid_download_version(value)) {
        return (StatusCode::BAD_REQUEST, "Invalid version").into_response();
    }
    if !is_downloadable_artifact(artifact) {
        return (StatusCode::BAD_REQUEST, "Unknown artifact name").into_response();
    }

    for dir in candidate_dirs {
        if let Some(version) = version {
            if staged_download_version(&dir).await.as_deref() != Some(version) {
                continue;
            }
        }
        if let Some(binary) = artifact.strip_suffix(".sha256") {
            // The staged inventory is authoritative and costs no hashing; derive a digest only for
            // a legacy directory without one, and only when this directory supplies the binary.
            if tokio::fs::symlink_metadata(dir.join(binary))
                .await
                .is_ok_and(|meta| meta.file_type().is_file())
            {
                if let Some(line) = staged_inventory_line(&dir, binary).await {
                    return line.into_response();
                }
            }
            match staged_artifact_checksum(&dir, binary).await {
                Ok(checksum) => return checksum.into_response(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(%error, %binary, "cannot checksum staged artifact");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Cannot checksum staged artifact",
                    )
                        .into_response();
                }
            }
        }
        // Never send clients to GitHub for sums when this directory supplies binaries.
        // Legacy staging directories may not yet contain an inventory.
        if matches!(artifact, "SHA256SUMS" | "SHA256SUMS.txt") {
            for name in ["SHA256SUMS", "SHA256SUMS.txt"] {
                let path = dir.join(name);
                if tokio::fs::symlink_metadata(&path)
                    .await
                    .is_ok_and(|meta| meta.file_type().is_file())
                {
                    match tokio::fs::read_to_string(path).await {
                        Ok(sums) => return sums.into_response(),
                        Err(error) => {
                            tracing::warn!(%error, "cannot read staged checksums");
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Cannot read staged checksums",
                            )
                                .into_response();
                        }
                    }
                }
            }
            let mut sums = String::new();
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(%error, "cannot read staging directory");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Cannot read staging directory",
                    )
                        .into_response();
                }
            };
            loop {
                let entry = match entries.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "cannot enumerate staged artifacts");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Cannot enumerate staged artifacts",
                        )
                            .into_response();
                    }
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !is_downloadable_artifact(name)
                    || name.ends_with(".sha256")
                    || name.starts_with("SHA256SUMS")
                {
                    continue;
                }
                if !entry.file_type().await.is_ok_and(|kind| kind.is_file()) {
                    continue;
                }
                match staged_artifact_checksum(&dir, name).await {
                    Ok(checksum) => sums.push_str(&checksum),
                    Err(error) => {
                        tracing::warn!(%error, %name, "cannot checksum staged artifact");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Cannot checksum staged artifact",
                        )
                            .into_response();
                    }
                }
            }
            if !sums.is_empty() {
                return sums.into_response();
            }
        }
        let file_path = dir.join(artifact);
        if let Ok(meta) = tokio::fs::symlink_metadata(&file_path).await {
            if meta.file_type().is_file() {
                if let Ok(file) = tokio::fs::File::open(&file_path).await {
                    // Stream the binary instead of reading tens of MB into memory per request.
                    let body = futures_util::stream::unfold(file, |mut file| async move {
                        use tokio::io::AsyncReadExt as _;
                        let mut chunk = bytes::BytesMut::with_capacity(64 * 1024);
                        match file.read_buf(&mut chunk).await {
                            Ok(0) => None,
                            Ok(_) => Some((Ok::<_, std::io::Error>(chunk.freeze()), file)),
                            Err(error) => Some((Err(error), file)),
                        }
                    });
                    // Every name comes from the fixed allowlist above, so it is safe to quote.
                    let disposition = format!("attachment; filename=\"{artifact}\"");
                    let mut response = Body::from_stream(body).into_response();
                    let headers = response.headers_mut();
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/octet-stream"),
                    );
                    if let Ok(value) = HeaderValue::from_str(&disposition) {
                        headers.insert(header::CONTENT_DISPOSITION, value);
                    }
                    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.len()));
                    return response;
                }
            }
        }
    }

    // Stable releases publish both `SHA256SUMS` (minisign-signed) and `SHA256SUMS.txt`, so the
    // requested name is passed through unchanged.
    let base = match version {
        Some(version) => {
            format!("https://github.com/Indosaram/ferryx/releases/download/v{version}")
        }
        None => "https://github.com/Indosaram/ferryx/releases/latest/download".to_string(),
    };
    let github_url = format!("{base}/{artifact}");
    axum::response::Redirect::temporary(&github_url).into_response()
}

#[cfg(all(test, unix))]
fn download_artifact_router(candidate_dirs: Vec<std::path::PathBuf>) -> axum::Router {
    use axum::routing::get;
    let version_dirs = candidate_dirs.clone();
    axum::Router::new()
        .route("/download/version", get(move || {
            let dirs = version_dirs.clone();
            async move { download_version_from_dirs(dirs).await }
        }))
        .route("/download/{artifact}", get(move |
            axum::extract::Path(artifact): axum::extract::Path<String>,
            axum::extract::Query(query): axum::extract::Query<DownloadQuery>,
        | {
            let dirs = candidate_dirs.clone();
            async move { download_cli_artifact_with_version(&artifact, query.version.as_deref(), dirs).await }
        }))
}

fn extract_bearer_token(headers: &HeaderMap, query_token: Option<&str>) -> Option<String> {
    if let Some(value) = headers.get(axum::http::header::AUTHORIZATION) {
        if let Ok(text) = value.to_str() {
            if let Some(token) = text.strip_prefix("Bearer ") {
                return Some(token.to_string());
            }
        }
    }
    query_token.map(|s| s.to_string())
}

#[derive(Debug, Deserialize)]
struct AuthQuery {
    token: Option<String>,
}

/// `GET /tunnel/control` - the desktop daemon's long-lived control channel.
///
/// Without a legacy bearer token, the upgraded socket must prove ownership
/// of its public key before it can allocate or receive sessions.
async fn control_handler(
    ws: WebSocketUpgrade,
    axum::extract::Query(query): axum::extract::Query<AuthQuery>,
    headers: HeaderMap,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    State(state): State<RelayState>,
) -> Result<Response, (StatusCode, String)> {
    let ip = peer_ip(peer);
    if !state.admit(ip, Instant::now()) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Admission limit exceeded".into(),
        ));
    }
    let token = extract_bearer_token(&headers, query.token.as_deref());
    let machine_id = headers
        .get("x-ferryx-machine-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let capabilities = daemon_capabilities(&headers);
    if let Some(token) = &token {
        // Legacy identities remain token-keyed. Never allow a bearer to replace
        // a previously bound Ed25519 identity, even if their strings coincide.
        if !state.validate_machine_token(token)
            || state.inner.machine_public_keys.lock().contains_key(token)
        {
            state.record_auth(ip, false);
            return Err((StatusCode::UNAUTHORIZED, "Invalid Machine Token".into()));
        }
    }

    Ok(ws
        .max_message_size(MAX_MESSAGE_SIZE)
        .max_frame_size(MAX_MESSAGE_SIZE)
        .read_buffer_size(CONTROL_READ_BUFFER)
        .on_upgrade(move |socket| {
            authenticate_control_socket(socket, state, token, machine_id, capabilities, ip)
        }))
}

// Do not trust forwarding headers. Servers must supply ConnectInfo from the
// accepted TCP socket; embeddings without it share one conservative bucket.
fn peer_ip(peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>) -> IpAddr {
    peer.map(|axum::Extension(ConnectInfo(addr))| addr.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

async fn authenticate_control_socket(
    mut socket: WebSocket,
    state: RelayState,
    token: Option<String>,
    machine_id: Option<String>,
    capabilities: Arc<[String]>,
    ip: IpAddr,
) {
    if let Some(token) = token {
        state.record_auth(ip, true);
        handle_control_socket(socket, state, token, machine_id, capabilities, false).await;
        return;
    }
    let challenge = ControlChallenge {
        nonce: uuid::Uuid::new_v4().to_string(),
        timestamp: current_time_secs(),
        audience: Some(state.inner.control_audience.clone()),
        // Only an account-enabled relay can answer lease requests; without account state a
        // daemon keeps today's single-machine behavior.
        capabilities: match state.account_state() {
            Some(account) => crate::ipc::run_blocking(move || {
                Ok(supervisor_lease_capabilities(&account.data_dir))
            })
            .await
            .unwrap_or_else(|_| vec![SUPERVISOR_LEASE_CAPABILITY.to_string()]),
            None => Vec::new(),
        },
    };
    // Set false when a refusal is not the caller's credential (billing, suspension, disk).
    let mut credential_failure = true;
    let authenticate = async {
        socket
            .send(Message::Text(
                serde_json::to_string(&challenge).unwrap().into(),
            ))
            .await
            .map_err(|error| error.to_string())?;
        // Keepalives may precede the auth frame; the outer timeout still bounds the wait.
        let auth = loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => {
                    break serde_json::from_str::<ControlAuth>(&text)
                        .map_err(|_| "Invalid ControlAuth frame".to_string())?
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return Err("Expected ControlAuth text frame".to_string()),
            }
        };
        if auth.machine_id.is_empty() || state.validate_machine_token(&auth.machine_id) {
            return Err("Invalid or reserved machine ID".to_string());
        }
        if current_time_secs().abs_diff(auth.timestamp) > 60 {
            return Err("Authentication timestamp expired".to_string());
        }
        // The signature must cover THIS relay's audience. A client that predates the
        // audience field is accepted only while this relay still runs the legacy
        // audience, so a deployment that sets its own origin cannot be presented with
        // a signature minted for a different relay.
        if auth.timestamp != challenge.timestamp
            || !verify_control_challenge(
                &auth.public_key,
                &auth.machine_id,
                &state.inner.control_audience,
                &challenge.nonce,
                auth.timestamp,
                &auth.signature,
            )
        {
            return Err("Invalid machine signature".to_string());
        }
        // The credential checks passed; from here a slow or failed bind (billing, disk) is not
        // the caller's fault unless the bind itself refuses the key or enrollment token.
        credential_failure = false;
        let auth_for_bind = auth.clone();
        let state_for_bind = state.clone();
        let bound =
            crate::ipc::run_blocking(move || Ok(state_for_bind.bind_machine_key(&auth_for_bind)))
                .await
                .map_err(|error| error.to_string())?;
        if let Err(error) = bound {
            // Only a key or enrollment-token mismatch is the daemon's own credential problem;
            // billing, suspension and persistence refusals are not.
            credential_failure = error == MACHINE_ID_CLAIMED || error == ENROLLMENT_TOKEN_REQUIRED;
            return Err(error);
        }
        Ok(auth.machine_id)
    };
    let result = match timeout(CONTROL_AUTH_TIMEOUT, authenticate).await {
        Ok(result) => result,
        Err(_) => Err("Control authentication timed out".to_string()),
    };
    // Only a credential the daemon got wrong counts toward the per-IP lockout. A billing
    // outage, a suspended owner or a disk error is the relay's or the account's state, and
    // locking the IP for it would lock out every daemon behind that address.
    match &result {
        Ok(_) => state.record_auth(ip, true),
        Err(_) if credential_failure => state.record_auth(ip, false),
        Err(_) => {}
    }
    let response = ControlAuthResponse {
        success: result.is_ok(),
        error: result.as_ref().err().cloned(),
    };
    if !matches!(
        timeout(
            CONTROL_AUTH_TIMEOUT,
            socket.send(Message::Text(
                serde_json::to_string(&response).unwrap().into()
            ))
        )
        .await,
        Ok(Ok(()))
    ) {
        tracing::warn!("relay authentication response send failed or timed out");
        return;
    }
    match result {
        Ok(machine_id) => {
            handle_control_socket(socket, state, machine_id, None, capabilities, true).await
        }
        Err(ref err) => {
            if err == "REMOTE_SUSPENDED" {
                let close_frame = axum::extract::ws::CloseFrame {
                    code: axum::extract::ws::close_code::POLICY,
                    reason: "REMOTE_SUSPENDED".into(),
                };
                if !matches!(
                    timeout(
                        CONTROL_AUTH_TIMEOUT,
                        socket.send(Message::Close(Some(close_frame)))
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    tracing::debug!("relay rejected control socket close failed or timed out");
                }
            } else if !matches!(
                timeout(CONTROL_AUTH_TIMEOUT, socket.close()).await,
                Ok(Ok(()))
            ) {
                tracing::debug!("relay rejected control socket close failed or timed out");
            }
        }
    }
}

async fn handle_control_socket(
    mut socket: WebSocket,
    state: RelayState,
    machine_token: String,
    machine_id: Option<String>,
    // What this control upgrade advertised (`DAEMON_CAPABILITIES_HEADER`).
    capabilities: Arc<[String]>,
    // True when `machine_token` is the Ed25519-authenticated machine id itself. Such a socket
    // speaks only for that id and may never bind an alias.
    key_authenticated: bool,
) {
    let registration = if key_authenticated {
        Some(state.register_control_channel_handle(machine_token.clone(), capabilities))
    } else {
        let announced = machine_id.clone();
        let token = machine_token.clone();
        state.register_control_channel_if(machine_token.clone(), capabilities, |channels| {
            !token_held_by_another_machine(channels, &token, announced.as_deref())
        })
    };
    let Some((generation, mut notices, mut grants, own_channel, own_grant)) = registration else {
        // Refusing the newcomer keeps the live holder; replacing it would only make the two
        // daemons that share this token displace each other on every reconnect.
        tracing::warn!("relay refused a second machine on a shared machine token");
        let close_frame = axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: MACHINE_TOKEN_IN_USE.into(),
        };
        if !matches!(
            timeout(
                TRANSFER_TIMEOUT,
                socket.send(Message::Close(Some(close_frame)))
            )
            .await,
            Ok(Ok(()))
        ) {
            tracing::debug!("relay shared-token refusal close failed or timed out");
        }
        return;
    };
    let mut pending_grant: Option<oneshot::Sender<AccountGrantOfferDelivered>> = None;
    // An announced alias another live generation still holds (for example this daemon's own
    // previous, half-open socket) is retried on later inbound frames until that holder is gone.
    let mut pending_alias = machine_id.filter(|id| id != &machine_token);
    if let Some(id) = pending_alias.clone() {
        if state.bind_control_alias_for(&own_channel, &own_grant, id) {
            pending_alias = None;
        } else {
            tracing::warn!("relay deferred a control alias another live machine holds");
        }
    }
    let mut suspension = state.control_suspension_receiver(generation);
    // The daemon pings every 15 s. A socket that sends nothing at all for this long is
    // half-open, and must stop being offered sessions it will never answer.
    let mut read_deadline = tokio::time::Instant::now() + CONTROL_READ_IDLE;
    // An account machine's `last_seen_at` is refreshed while its channel stays open.
    let touch_period = state.machine_touch_interval();
    let mut touch_ticks =
        tokio::time::interval_at(tokio::time::Instant::now() + touch_period, touch_period);
    touch_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = touch_ticks.tick(), if key_authenticated => {
                let touch_state = state.clone();
                let machine_id = machine_token.clone();
                if let Err(error) = crate::ipc::run_blocking(move || {
                    touch_state.touch_account_machine(&machine_id);
                    Ok(())
                })
                .await
                {
                    tracing::warn!(%error, "relay machine touch task failed");
                }
                #[cfg(test)]
                state.inner.machine_touches.send_modify(|count| *count += 1);
            }
            _ = tokio::time::sleep_until(read_deadline) => {
                tracing::warn!("relay control socket idle; closing");
                let close_frame = axum::extract::ws::CloseFrame {
                    code: axum::extract::ws::close_code::AWAY,
                    reason: "control channel idle".into(),
                };
                let _ = timeout(TRANSFER_TIMEOUT, socket.send(Message::Close(Some(close_frame)))).await;
                break;
            }
            reason = next_suspension_reason(&mut suspension) => {
                // The owner's grace period ended: end the tunnel with the exact reason
                // instead of leaving a live control channel behind for a stopped account.
                let close_frame = axum::extract::ws::CloseFrame {
                    code: axum::extract::ws::close_code::POLICY,
                    reason: reason.into(),
                };
                if !matches!(
                    timeout(TRANSFER_TIMEOUT, socket.send(Message::Close(Some(close_frame)))).await,
                    Ok(Ok(()))
                ) {
                    tracing::warn!("relay suspended control close failed or timed out");
                }
                break;
            }
            // One delivery at a time: the daemon's ack carries no reliable correlation, so a
            // second grant waits until the first is acknowledged or its caller gave up.
            _ = async {
                if let Some(ack) = pending_grant.as_mut() {
                    ack.closed().await;
                }
            }, if pending_grant.is_some() => {
                // The caller timed out; its slot must not capture the next delivery's ack.
                pending_grant = None;
            }
            grant = grants.recv(), if pending_grant.is_none() => {
                let Some(GrantDeliveryRequest { delivery, ack }) = grant else { break };
                let Ok(payload) = serde_json::to_string(&delivery) else { continue };
                if !matches!(timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await, Ok(Ok(()))) {
                    tracing::warn!("relay grant delivery failed or timed out");
                    break;
                }
                pending_grant = Some(ack);
            }
            notice = notices.recv() => {
                let Some(notice) = notice else { break };
                let Ok(payload) = serde_json::to_string(&notice) else { continue };
                if !matches!(timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await, Ok(Ok(()))) {
                    tracing::warn!("relay control send failed or timed out");
                    break;
                }
            }
            incoming = socket.recv() => {
                read_deadline = tokio::time::Instant::now() + CONTROL_READ_IDLE;
                if let Some(id) = pending_alias.clone() {
                    if state.bind_control_alias_for(&own_channel, &own_grant, id) {
                        pending_alias = None;
                    }
                }
                match incoming {
                    Some(Ok(Message::Close(_))) => {
                        // Flush tungstenite's queued close acknowledgement back to the client
                        // so the client receives a clean close handshake rather than an abrupt drop.
                        match timeout(TRANSFER_TIMEOUT, socket.flush()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "relay control close flush IO error");
                            }
                            Err(_) => {
                                tracing::warn!("relay control close flush timed out");
                            }
                        }
                        break;
                    }
                    None => break,
                    Some(Ok(Message::Text(text))) => {
                        // The daemon answers a grant delivery with `AccountGrantOfferDelivered`;
                        // that frame fills the slot the caller of `deliver_grant_offer` waits on.
                        if pending_grant.is_some() {
                            if let Ok(delivered) =
                                serde_json::from_str::<AccountGrantOfferDelivered>(&text)
                            {
                                if let Some(ack) = pending_grant.take() {
                                    let _ = ack.send(delivered);
                                }
                                continue;
                            }
                        }
                        match serde_json::from_str::<ControlRequest>(&text).or_else(|_| {
                            serde_json::from_str::<RegisterPairingPin>(&text).map(ControlRequest::RegisterPairingPin)
                        }) {
                            Ok(ControlRequest::AllocateSession { opaque }) => {
                                let id = uuid::Uuid::new_v4().to_string();
                                match state.try_issue_session_of_kind(&machine_token, &id, Some(generation), opaque, SessionKind::Http) {
                                    Ok(()) => {}
                                    // A full budget is transient: tell the daemon and keep its
                                    // control channel, or every busy moment becomes a reconnect.
                                    Err(IssueRejection::Busy) => {
                                        tracing::warn!("relay session allocation rejected: busy");
                                        let payload = serde_json::json!({"type": "AllocateSessionRejected", "reason": "busy"}).to_string();
                                        if !matches!(timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(payload.into()))).await, Ok(Ok(()))) {
                                            tracing::warn!("relay allocation rejection send failed or timed out");
                                            break;
                                        }
                                    }
                                    Err(rejection) => {
                                        tracing::warn!(?rejection, "relay session allocation rejected");
                                        break;
                                    }
                                }
                            }
                            Ok(ControlRequest::RegisterPairingPin(registration)) => {
                                let foreign = !registration.machine_id.is_empty()
                                    && registration.machine_id != machine_token;
                                // An Ed25519 socket speaks only for its authenticated id; a token
                                // socket may alias an id no other live machine holds.
                                let alias_refused = foreign
                                    && (key_authenticated
                                        || !state.bind_control_alias_for(
                                            &own_channel,
                                            &own_grant,
                                            registration.machine_id.clone(),
                                        ));
                                let target_machine = if !registration.machine_id.is_empty() {
                                    registration.machine_id.clone()
                                } else {
                                    machine_token.clone()
                                };
                                let ack_generation = registration.generation;
                                let ack_pin = registration.pin.clone();
                                let status = if alias_refused {
                                    "Machine ID does not match this control identity"
                                } else {
                                    match state.register_pairing(&target_machine, generation, registration) {
                                        Ok(()) => "ready",
                                        Err(error) => error,
                                    }
                                };
                                let ack = RegisterPairingPinAck {
                                    generation: ack_generation,
                                    pin: ack_pin,
                                    machine_id: target_machine,
                                    status: status.into(),
                                };
                                if !matches!(timeout(TRANSFER_TIMEOUT, socket.send(Message::Text(serde_json::to_string(&ack).unwrap().into()))).await, Ok(Ok(()))) {
                                    tracing::warn!("relay pairing acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorLeaseAcquire(request)) => {
                                if !send_supervisor_lease_ack(&mut socket, &state, &machine_token, SupervisorLeaseRequest::SupervisorLeaseAcquire(request)).await {
                                    tracing::warn!("relay supervisor lease acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorLeaseRenew(request)) => {
                                if !send_supervisor_lease_ack(&mut socket, &state, &machine_token, SupervisorLeaseRequest::SupervisorLeaseRenew(request)).await {
                                    tracing::warn!("relay supervisor lease acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorLeaseRelease(request)) => {
                                if !send_supervisor_lease_ack(&mut socket, &state, &machine_token, SupervisorLeaseRequest::SupervisorLeaseRelease(request)).await {
                                    tracing::warn!("relay supervisor lease acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorLeaseQuery(request)) => {
                                if !send_supervisor_lease_ack(&mut socket, &state, &machine_token, SupervisorLeaseRequest::SupervisorLeaseQuery(request)).await {
                                    tracing::warn!("relay supervisor lease acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorBotList(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorBotList(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorBotCreate(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorBotCreate(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorBotRename(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorBotRename(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorBotDelete(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorBotDelete(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorHolderLookup(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorHolderLookup(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Ok(ControlRequest::SupervisorTokenClaim(request)) => {
                                if !send_supervisor_bot_ack(&mut socket, &state, &machine_token, SupervisorBotRequest::SupervisorTokenClaim(request)).await {
                                    tracing::warn!("relay supervisor bot acknowledgment failed");
                                    break;
                                }
                            }
                            Err(error) => tracing::warn!(%error, "invalid relay control request"),
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if !matches!(
                            timeout(TRANSFER_TIMEOUT, socket.send(Message::Pong(payload))).await,
                            Ok(Ok(()))
                        ) {
                            tracing::warn!("relay control pong failed or timed out");
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        tracing::warn!(%error, "relay control receive failed");
                        break;
                    }
                }
            }
        }
    }
    state.unregister_control_channel(&machine_token, generation);
}

/// `GET /tunnel/data/:session_id` - the desktop daemon's data channel for a
/// specific session, opened after receiving a control-channel notification.
async fn data_handler(
    ws: WebSocketUpgrade,
    AxumPath(session_id): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    State(state): State<RelayState>,
) -> Result<Response, StatusCode> {
    upgrade_half(ws, state, session_id, HalfKind::Data, peer_ip(peer))
}

/// `GET /tunnel/client/:session_id` - the remote client's channel for a
/// specific session.
async fn client_handler(
    ws: WebSocketUpgrade,
    AxumPath(session_id): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    State(state): State<RelayState>,
) -> Result<Response, StatusCode> {
    upgrade_half(ws, state, session_id, HalfKind::Client, peer_ip(peer))
}

/// `GET /tunnel/opaque/:session_id` - the account client's channel for a session whose
/// traffic it encrypts end to end. The relay splices frames verbatim through
/// `proxy_sockets` and never runs a WebSocket handshake over them, so no plaintext of this
/// session passes through the relay.
async fn opaque_handler(
    ws: WebSocketUpgrade,
    AxumPath(session_id): AxumPath<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    State(state): State<RelayState>,
) -> Result<Response, StatusCode> {
    upgrade_half(ws, state, session_id, HalfKind::Opaque, peer_ip(peer))
}

fn upgrade_half(
    ws: WebSocketUpgrade,
    state: RelayState,
    session_id: String,
    kind: HalfKind,
    ip: IpAddr,
) -> Result<Response, StatusCode> {
    // Issued session capabilities are already bounded by the pending-session
    // capacity, expiry, generation and duplicate-half guards. Do not charge
    // their redemption to the shared proxy IP's unauthenticated attempt limit.
    let (generation, outcome) = match state.reserve_half(&session_id, kind) {
        Ok(reservation) => reservation,
        Err(status) => {
            return Err(if state.admit(ip, Instant::now()) {
                status
            } else {
                StatusCode::TOO_MANY_REQUESTS
            });
        }
    };
    let guard = SessionGuard {
        armed: true,
        state,
        session_id,
        generation,
    };
    let lifetime = guard.state.session_lifetime(&guard.session_id);
    // Only a ws-bridge session's data half carries whole gateway messages above the default.
    let max_message = if kind == HalfKind::Data {
        guard.state.session_data_max_message(&guard.session_id)
    } else {
        MAX_MESSAGE_SIZE
    };
    Ok(ws
        .max_message_size(max_message)
        .max_frame_size(max_message)
        .read_buffer_size(SESSION_READ_BUFFER)
        .on_upgrade(move |socket| handle_half_socket(socket, guard, outcome, kind, lifetime)))
}

/// Registers `socket` as one half of `session_id`'s pairing. If the
/// opposite half is already waiting, hands `socket` to it directly and
/// returns immediately (the other task drives the proxy). Otherwise waits
/// (bounded by [`SESSION_PAIRING_TIMEOUT`]) for the opposite half to show
/// up, then proxies frames bidirectionally between the two sockets until
/// either side disconnects.
async fn handle_half_socket(
    mut socket: WebSocket,
    mut guard: SessionGuard,
    outcome: PairingOutcome,
    kind: HalfKind,
    lifetime: Duration,
) {
    match outcome {
        PairingOutcome::HandOff(tx) => {
            if tx.send(socket).is_ok() {
                // The waiting task owns cleanup after a successful transfer.
                guard.armed = false;
            } else {
                tracing::warn!("relay counterpart disconnected before handoff");
            }
        }
        PairingOutcome::Waiting { mut rx } => {
            let mut suspension = guard.state.session_suspension_receiver(&guard.session_id);
            // Whoever reserves the first half drives the splice, so this task's own half is
            // `kind` and the half that arrives second is the opposite one.
            let browser_side = if matches!(kind, HalfKind::Data) {
                BrowserSide::Peer
            } else {
                BrowserSide::Own
            };
            let deadline = tokio::time::Instant::now() + lifetime;
            let transfer = async {
                let mut buffered = Vec::new();
                let mut bytes = 0;
                let pairing = async {
                    let mut suspended = suspension.borrow_and_update().clone();
                    while suspended.is_none() {
                        tokio::select! {
                            peer = &mut rx => {
                                return Ok::<PairingWait, anyhow::Error>(match peer {
                                    Ok(peer) => PairingWait::Paired(peer),
                                    Err(_) => PairingWait::Abandoned,
                                });
                            }
                            reason = next_suspension_reason(&mut suspension) => {
                                suspended = Some(reason);
                            }
                            incoming = socket.recv() => {
                                match incoming {
                                    Some(Ok(Message::Close(_))) | None => anyhow::bail!("pending peer disconnected"),
                                    Some(Err(error)) => return Err(error.into()),
                                    Some(Ok(message)) => {
                                        bytes += match &message {
                                            Message::Text(text) => text.len(),
                                            Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
                                            Message::Close(_) => 0,
                                        };
                                        if bytes > MAX_MESSAGE_SIZE || buffered.len() >= 100 {
                                            anyhow::bail!("pending frame buffer limit exceeded");
                                        }
                                        buffered.push(message);
                                    }
                                }
                            }
                        }
                    }
                    // The `select!` above borrows `socket` for receiving, so the close frame is
                    // sent here, where the socket is free to write again.
                    Ok(PairingWait::Suspended(suspended.unwrap_or_default()))
                };
                let pairing_result = timeout(SESSION_PAIRING_TIMEOUT, pairing).await;
                let mut peer = match pairing_result {
                    Ok(Ok(PairingWait::Paired(peer))) => peer,
                    // Timed out, or the entry was retired (by the sweeper at the same deadline)
                    // before the opposite half arrived.
                    Err(_) | Ok(Ok(PairingWait::Abandoned)) => {
                        if browser_side == BrowserSide::Own {
                            close_browser(
                                &mut socket,
                                axum::extract::ws::close_code::AGAIN,
                                "machine did not connect",
                            )
                            .await;
                        }
                        anyhow::bail!("relay session pairing timed out");
                    }
                    Ok(Err(error)) => return Err(error),
                    Ok(Ok(PairingWait::Suspended(reason))) => {
                        if browser_side == BrowserSide::Own {
                            close_suspended_browser(&mut socket, &reason).await;
                        }
                        anyhow::bail!("relay session suspended before its halves paired: {reason}");
                    }
                };
                #[cfg(test)]
                let tap = guard
                    .state
                    .inner
                    .spliced_taps
                    .lock()
                    .get(&guard.session_id)
                    .cloned();
                for message in buffered {
                    #[cfg(test)]
                    if let Some(tap) = &tap {
                        match &message {
                            Message::Binary(data) => tap.lock().extend_from_slice(data),
                            Message::Text(text) => tap.lock().extend_from_slice(text.as_bytes()),
                            _ => {}
                        }
                    }
                    timeout(TRANSFER_TIMEOUT, peer.send(message)).await??;
                }
                proxy_sockets(
                    socket,
                    peer,
                    browser_side,
                    suspension,
                    deadline,
                    #[cfg(test)]
                    tap,
                )
                .await
            };
            // The browser-facing pump closes with a reason at `deadline`; the outer bound only
            // backstops that best-effort close.
            match timeout(lifetime + TRANSFER_TIMEOUT, transfer).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "relay session failed"),
                Err(error) => tracing::warn!(%error, "relay session lifetime exceeded"),
            }
            drop(guard);
        }
    }
}

/// Best-effort close of a browser-facing socket with a code and reason, bounded by
/// [`TRANSFER_TIMEOUT`].
async fn close_browser(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    };
    if !matches!(
        timeout(TRANSFER_TIMEOUT, socket.send(Message::Close(Some(frame)))).await,
        Ok(Ok(()))
    ) {
        tracing::debug!(reason, "relay browser close frame was not delivered");
    }
}

/// Sends the exact suspension reason to a browser-facing socket before its session ends.
async fn close_suspended_browser(socket: &mut WebSocket, reason: &str) {
    let frame = axum::extract::ws::CloseFrame {
        code: axum::extract::ws::close_code::POLICY,
        reason: reason.to_owned().into(),
    };
    if !matches!(
        timeout(TRANSFER_TIMEOUT, socket.send(Message::Close(Some(frame)))).await,
        Ok(Ok(()))
    ) {
        tracing::warn!("relay suspended close frame was not delivered");
    }
}

/// Proxies WebSocket frames bidirectionally between `a` and `b` until
/// either side closes or errors, or the suspension sweeper ends the session.
///
/// `browser_side` names the half that faces the remote browser. Only the direction that
/// writes to that half watches `suspension`, so a suspended session ends with the exact
/// reason on the browser's socket and the daemon half is torn down with it.
async fn proxy_sockets(
    a: WebSocket,
    b: WebSocket,
    browser_side: BrowserSide,
    suspension: watch::Receiver<Option<String>>,
    deadline: tokio::time::Instant,
    #[cfg(test)] tap: Option<Arc<Mutex<Vec<u8>>>>,
) -> anyhow::Result<()> {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();

    #[cfg(test)]
    let tap_a = tap.clone();
    // `a_to_b` writes to the peer half; `b_to_a` writes to this task's own half.
    let mut peer_suspension = (browser_side == BrowserSide::Peer).then(|| suspension.clone());
    let mut own_suspension = (browser_side == BrowserSide::Own).then_some(suspension);
    let peer_deadline = (browser_side == BrowserSide::Peer).then_some(deadline);
    let own_deadline = (browser_side == BrowserSide::Own).then_some(deadline);
    let a_to_b = pump_relay_direction(
        &mut a_rx,
        &mut b_tx,
        &mut peer_suspension,
        peer_deadline,
        #[cfg(test)]
        tap_a.as_ref(),
    );
    #[cfg(test)]
    let tap_b = tap;
    let b_to_a = pump_relay_direction(
        &mut b_rx,
        &mut a_tx,
        &mut own_suspension,
        own_deadline,
        #[cfg(test)]
        tap_b.as_ref(),
    );

    tokio::select! {
        result = a_to_b => result,
        result = b_to_a => result,
    }
}

/// Pumps one direction of a relay session until either side closes, and — when this
/// direction writes to the browser half — until the suspension sweeper arms `suspension`,
/// at which point the exact reason is sent before the session is torn down.
async fn pump_relay_direction(
    rx: &mut futures_util::stream::SplitStream<WebSocket>,
    tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    suspension: &mut Option<watch::Receiver<Option<String>>>,
    // Set only on the direction that writes to the browser half: at the session lifetime the
    // browser is told why its socket ends instead of seeing an abnormal close.
    deadline: Option<tokio::time::Instant>,
    #[cfg(test)] tap: Option<&Arc<Mutex<Vec<u8>>>>,
) -> anyhow::Result<()> {
    use futures_util::FutureExt as _;
    // Frames are queued with `feed` and flushed only when the next frame is not already
    // waiting, so a burst of small frames costs one write rather than one per frame.
    // A burst is capped so a peer that never pauses still gets flushed and the suspension and
    // lifetime signals are still observed.
    const MAX_UNFLUSHED_FRAMES: usize = 32;
    let mut unflushed = 0usize;
    loop {
        let ready = if unflushed < MAX_UNFLUSHED_FRAMES {
            rx.next().now_or_never()
        } else {
            None
        };
        let incoming = match ready {
            Some(incoming) => incoming,
            None => {
                if unflushed > 0 {
                    timeout(TRANSFER_TIMEOUT, tx.flush()).await??;
                    unflushed = 0;
                }
                tokio::select! {
                    incoming = rx.next() => incoming,
                    reason = await_suspension(suspension) => {
                        let frame = axum::extract::ws::CloseFrame {
                            code: axum::extract::ws::close_code::POLICY,
                            reason: reason.into(),
                        };
                        timeout(TRANSFER_TIMEOUT, tx.send(Message::Close(Some(frame)))).await??;
                        return Ok(());
                    }
                    _ = async { tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)).await }, if deadline.is_some() => {
                        let frame = axum::extract::ws::CloseFrame {
                            code: axum::extract::ws::close_code::AWAY,
                            reason: "session lifetime exceeded".into(),
                        };
                        timeout(TRANSFER_TIMEOUT, tx.send(Message::Close(Some(frame)))).await??;
                        return Ok(());
                    }
                }
            }
        };
        let Some(msg) = incoming else {
            if unflushed > 0 {
                timeout(TRANSFER_TIMEOUT, tx.flush()).await??;
            }
            return Ok(());
        };
        let msg = match msg {
            Ok(msg) => msg,
            Err(error) => {
                // A peer that sent its last frame and then dropped the socket surfaces the drop
                // here; frames already fed must still reach the other side.
                if unflushed > 0 {
                    let _ = timeout(TRANSFER_TIMEOUT, tx.flush()).await;
                }
                return Err(error.into());
            }
        };
        let is_close = matches!(msg, Message::Close(_));
        #[cfg(test)]
        if let Some(tap) = tap {
            match &msg {
                Message::Binary(bytes) => tap.lock().extend_from_slice(bytes),
                Message::Text(text) => tap.lock().extend_from_slice(text.as_bytes()),
                _ => {}
            }
        }
        timeout(TRANSFER_TIMEOUT, tx.feed(msg)).await??;
        unflushed += 1;
        if is_close {
            timeout(TRANSFER_TIMEOUT, tx.flush()).await??;
            return Ok(());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    // `FERRYX_DOWNLOADS_DIR` is process-global and the harness runs tests in parallel
    // threads, so every test that sets it must hold this guard for the whole body.
    static DOWNLOAD_DIR_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    thread_local! {
        static PROBE_ENROLLMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn probe_enrollment_transaction(path: &std::path::Path, boundary: &str) {
        if !PROBE_ENROLLMENT.get() {
            return;
        }
        // A separate process must not acquire the transaction lock while production
        // is reloading or publishing. No timing or two-reader rendezvous is involved.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote::relay_server::tests::test_relay_transaction_lock_probe_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FERRYX_P23_PROBE_KEY_FILE", path)
            .output()
            .expect("run owned transaction probe process");
        assert!(
            output.status.success(),
            "cross-process transaction exclusion failed at {boundary}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_relay_transaction_lock_probe_child() {
        let Some(path) = std::env::var_os("FERRYX_P23_PROBE_KEY_FILE") else {
            return;
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(std::path::PathBuf::from(path).with_extension("tx.lock"))
            .unwrap();
        assert!(
            matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "enrollment must hold a cross-process lock throughout reload and publication"
        );
    }

    #[test]
    fn test_relay_key_store_transaction_is_cross_process() {
        struct ProbeGuard;
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                PROBE_ENROLLMENT.set(false);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine_keys.json");
        let first = RelayState::new_with_key_store(vec![], &path).unwrap();
        let second = RelayState::new_with_key_store(vec![], &path).unwrap();
        let auth = |seed, machine: &str| ControlAuth {
            machine_id: machine.to_owned(),
            public_key: identity(seed, machine).public_key,
            display_name: machine.to_owned(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        PROBE_ENROLLMENT.set(true);
        let _probe = ProbeGuard;
        first.bind_machine_key(&auth(41, "alpha-machine")).unwrap();
        second.bind_machine_key(&auth(42, "beta-machine")).unwrap();
        assert!(second.bind_machine_key(&auth(43, "alpha-machine")).is_err());
        let restarted = RelayState::new_with_key_store(vec![], &path).unwrap();
        assert_eq!(restarted.inner.machine_public_keys.lock().len(), 2);
        restarted
            .bind_machine_key(&auth(41, "alpha-machine"))
            .unwrap();
        restarted
            .bind_machine_key(&auth(42, "beta-machine"))
            .unwrap();
        assert!(restarted
            .bind_machine_key(&auth(43, "alpha-machine"))
            .is_err());
    }

    /// A machine that enrolled itself with its account must be able to open its control
    /// tunnel on an account-enabled private relay without an operator-issued static token.
    #[test]
    fn account_enrolled_machine_binds_without_a_static_enrollment_token() {
        let tmp = tempfile::tempdir().unwrap();
        // Private relay (tokens configured) that also serves an account service. The key
        // store is a temp path so the test never touches the operator's real store.
        let state = RelayState::new_with_key_store(
            vec!["operator-token".into()],
            tmp.path().join("keys.json"),
        )
        .unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        // The account store pins machine "owned-machine" to public key "pubkey-1".
        state.set_account_state(account);

        let enrolled = ControlAuth {
            machine_id: "owned-machine".into(),
            public_key: "pubkey-1".into(),
            display_name: "Owned Machine".into(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        state
            .bind_machine_key(&enrolled)
            .expect("an account-enrolled machine must bind without a static token");
    }

    /// The account alternative must not admit a machine the account store does not hold,
    /// and must not admit an enrolled machine id presented with a different key.
    #[test]
    fn account_enrollment_admission_rejects_unknown_machine_and_mismatched_key() {
        let tmp = tempfile::tempdir().unwrap();
        let state = RelayState::new_with_key_store(
            vec!["operator-token".into()],
            tmp.path().join("keys.json"),
        )
        .unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        state.set_account_state(account);

        let stranger = ControlAuth {
            machine_id: "never-enrolled".into(),
            public_key: "pubkey-1".into(),
            display_name: "Stranger".into(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        assert!(
            state.bind_machine_key(&stranger).is_err(),
            "a machine absent from the account store must not bind"
        );

        let impostor = ControlAuth {
            machine_id: "owned-machine".into(),
            public_key: "not-the-enrolled-key".into(),
            display_name: "Impostor".into(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        assert!(
            state.bind_machine_key(&impostor).is_err(),
            "an enrolled machine id with a different key must not bind"
        );
    }

    /// Without an account service the private-relay token requirement is unchanged.
    #[test]
    fn private_relay_without_an_account_service_still_requires_an_enrollment_token() {
        let tmp = tempfile::tempdir().unwrap();
        let state = RelayState::new_with_key_store(
            vec!["operator-token".into()],
            tmp.path().join("keys.json"),
        )
        .unwrap();
        let auth = ControlAuth {
            machine_id: "owned-machine".into(),
            public_key: "pubkey-1".into(),
            display_name: "Owned Machine".into(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        assert!(
            state.bind_machine_key(&auth).is_err(),
            "a token-only private relay must still refuse a tokenless machine"
        );

        let with_token = ControlAuth {
            enrollment_token: Some("operator-token".into()),
            ..auth
        };
        state
            .bind_machine_key(&with_token)
            .expect("the operator token must still be accepted");
    }

    /// End to end: an account-enrolled daemon with NO operator token opens its control tunnel
    /// against an account-enabled private relay, because the relay already pins its machine id
    /// to the key it enrolled. This is the gap that made `ferryx account enroll` insufficient.
    #[tokio::test]
    async fn account_enrolled_daemon_opens_its_control_tunnel_without_an_operator_token() {
        use crate::remote::relay_client::RelayClient;
        let tmp = tempfile::tempdir().unwrap();
        let state = RelayState::new_with_key_store(
            vec!["operator-token".into()],
            tmp.path().join("keys.json"),
        )
        .unwrap();
        let ident = identity(23, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        // Pin the enrolled record to the key the daemon will actually present.
        account
            .mutate(|store| {
                store
                    .machines
                    .get_mut("rec-owned")
                    .expect("rec-owned fixture")
                    .public_key = ident.public_key.clone();
                Ok(())
            })
            .expect("pin enrolled public key");
        let (base, relay) = spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

        // No `.with_enrollment_token(..)` on purpose: this is the account path.
        let client = RelayClient::with_identity(&base, ident, "127.0.0.1:1".to_string());
        let control = tokio::spawn(async move { client.run().await });

        let mut bound = false;
        for _ in 0..100 {
            if state
                .inner
                .machine_public_keys
                .lock()
                .contains_key("owned-machine")
            {
                bound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        control.abort();
        relay.abort();
        assert!(
            bound,
            "an account-enrolled daemon must open its control tunnel without an operator token"
        );
    }

    /// The same end-to-end path must NOT admit a daemon whose machine id is absent from the
    /// account store, even though it presents a well-formed key and no token.
    #[tokio::test]
    async fn unenrolled_daemon_cannot_open_a_control_tunnel_on_a_private_relay() {
        use crate::remote::relay_client::RelayClient;
        let tmp = tempfile::tempdir().unwrap();
        let state = RelayState::new_with_key_store(
            vec!["operator-token".into()],
            tmp.path().join("keys.json"),
        )
        .unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        let (base, relay) = spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

        let client = RelayClient::with_identity(
            &base,
            identity(29, "stranger-machine"),
            "127.0.0.1:1".to_string(),
        );
        let control = tokio::spawn(async move { client.run().await });
        tokio::time::sleep(Duration::from_millis(600)).await;
        let bound = state
            .inner
            .machine_public_keys
            .lock()
            .contains_key("stranger-machine");
        control.abort();
        relay.abort();
        assert!(
            !bound,
            "a machine absent from the account store must not open a control tunnel"
        );
    }

    #[test]
    fn machine_query_admission() {
        for query in [
            "ticket=t&daemonEpoch=01",
            "ticket=t&daemonEpoch=-1",
            "ticket=t&afterSequence=18446744073709551616",
            "ticket=t&daemonEpoch=1&daemonEpoch=2",
            "ticket=t&token=secret",
            "ticket=t&afterSequence=1.0",
        ] {
            assert!(
                axum::extract::Query::<super::TerminalSocketQuery>::try_from_uri(
                    &format!("http://localhost/?{query}").parse().unwrap()
                )
                .is_err(),
                "{query}"
            );
        }
        for query in [
            "path=a&path=b",
            "token=secret",
            "includeHidden=1",
            "path=%00",
            "path=%GG",
        ] {
            assert!(super::validate_http_query("fs/directories", Some(query)).is_err());
        }
        assert!(super::validate_http_query(
            "fs/directories",
            Some("path=%2Fa%252Fb&includeHidden=true")
        )
        .is_ok());
    }
    #[test]
    fn workspace_projects_admits_its_scope_query() {
        assert_eq!(
            validate_http_query("workspace/projects", Some("scope=desktopLocal")),
            Ok(())
        );
        assert_eq!(
            validate_http_query("workspace/projects", Some("other=1")),
            Err(StatusCode::BAD_REQUEST)
        );
    }
    #[test]
    fn vault_revocation_page_admits_its_cursor_and_epoch() {
        assert_eq!(
            validate_http_query("vault/revocations/page", Some("after=12&epoch=ring-1")),
            Ok(())
        );
        assert_eq!(
            validate_http_query("vault/revocations/page", Some("after=0")),
            Ok(())
        );
        assert_eq!(
            validate_http_query("vault/revocations/page", Some("after=1&lease=x")),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn r4_strict_utf8_query() {
        assert!(validate_http_query("fs/directories", Some("path=%2Ftmp%2F%EF%BF%BD")).is_ok());
        for query in [
            "path=%FF",
            "path=%C0%AF",
            "path=%ED%A0%80",
            "path=%E2%82",
            "path=%GG",
        ] {
            assert_eq!(
                validate_http_query("fs/directories", Some(query)),
                Err(StatusCode::BAD_REQUEST)
            );
        }
    }

    #[test]
    fn test_agent_history_search_denied_on_plaintext_relay() {
        assert!(!allowed_http_route(&Method::GET, "agent-history/search"));
        assert!(allowed_http_route(&Method::GET, "agent-history/sess-123"));
    }

    #[test]
    fn test_e2e_only_routes_denied_on_plaintext_relay() {
        assert_eq!(E2E_ONLY_ROUTES.len(), 31);
        test_agent_history_search_denied_on_plaintext_relay();
        for &(method, parts) in E2E_ONLY_ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let path = parts.join("/");
            assert!(!allowed_http_route(&method, &path), "{method} {path}");
        }
    }

    #[test]
    fn test_e2e_mutations_have_unknown_outcomes_on_dropped_replies() {
        for path in [
            "/api/v1/agent-control/inbox/inbox-123/answer",
            "/api/v1/agent-control/sessions/sess-123/scheduled-send",
            "/api/v1/worktrees/commit",
            "/api/v1/worktrees/push",
            "/api/v1/worktrees/land",
            "/api/v1/github/pr/create",
            "/api/v1/github/pr/merge",
        ] {
            assert!(outcome_unknown_mutation(&Method::POST, path), "{path}");
            assert!(outcome_unknown_mutation(
                &Method::POST,
                &format!("{path}?requestId=r-1")
            ));
            assert!(!outcome_unknown_mutation(&Method::GET, path), "{path}");
        }
        assert!(!outcome_unknown_mutation(
            &Method::POST,
            "/api/v1/worktrees/status"
        ));
        assert!(!outcome_unknown_mutation(
            &Method::POST,
            "/api/v1/github/pr/list"
        ));
    }

    #[test]
    fn test_supervisor_chat_peer_routes_are_e2e_only_and_device_routes_are_exact() {
        for path in [
            "supervisor/peer/chat",
            "supervisor/peer/memory-sync",
            "supervisor/peer/chat-attachment",
        ] {
            assert!(
                E2E_ONLY_ROUTES
                    .iter()
                    .any(|(method, parts)| *method == "POST" && parts.join("/") == path),
                "{path}"
            );
            assert!(!allowed_http_route(&Method::POST, path), "{path}");
        }
        for (method, path) in [
            (Method::POST, "supervisor/chat/attachments"),
            (Method::GET, "supervisor/chat/threads"),
            (Method::POST, "supervisor/chat/threads"),
            (Method::GET, "supervisor/chat/threads/thr-1"),
            (Method::POST, "supervisor/chat/threads/thr-1/children"),
            (Method::GET, "supervisor/chat/threads/thr-1/events"),
            (Method::POST, "supervisor/chat/threads/thr-1/turns"),
            (
                Method::POST,
                "supervisor/chat/threads/thr-1/turns/req-1/cancel",
            ),
            (Method::GET, "supervisor/chat/outbox"),
            (Method::DELETE, "supervisor/chat/outbox/req-1"),
            (Method::GET, "supervisor/harnesses"),
            (Method::GET, "supervisor/harnesses/discover"),
            (Method::GET, "supervisor/runtime-stamps"),
            (Method::GET, "supervisor/memories"),
            (Method::POST, "supervisor/memories"),
            (Method::DELETE, "supervisor/memories/mem-1"),
        ] {
            assert!(allowed_http_route(&method, path), "{method} {path}");
        }
        // No harness write, no other method on a chat route, no hub sync merge.
        for (method, path) in [
            (Method::POST, "supervisor/harnesses"),
            (Method::DELETE, "supervisor/harnesses/h-1"),
            (Method::DELETE, "supervisor/chat/threads/thr-1"),
            (Method::PUT, "supervisor/chat/threads/thr-1/turns"),
            (Method::GET, "supervisor/chat/threads/thr-1/turns"),
            (Method::POST, "supervisor/chat/outbox"),
            (Method::POST, "supervisor/runtime-stamps"),
            (Method::POST, "sync/memories/merge"),
            (Method::POST, "supervisor/memories/merge"),
        ] {
            assert!(!allowed_http_route(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn test_supervisor_chat_send_is_outcome_unknown_on_a_dropped_reply() {
        let turns = "/api/v1/supervisor/chat/threads/thr-1/turns";
        assert!(outcome_unknown_mutation(&Method::POST, turns));
        assert!(outcome_unknown_mutation(
            &Method::POST,
            &format!("{turns}?requestId=r-1")
        ));
        assert!(!outcome_unknown_mutation(&Method::GET, turns));
        assert!(!outcome_unknown_mutation(
            &Method::POST,
            "/api/v1/supervisor/chat/threads"
        ));
        assert!(!outcome_unknown_mutation(
            &Method::POST,
            "/api/v1/supervisor/memories"
        ));
    }

    #[test]
    fn only_a_supervisor_chat_send_gets_the_send_turn_body_bound() {
        fn limit(method: Method, route: &str) -> usize {
            forwarded_body_limit(&method, route, &format!("/api/v1/{route}"))
        }
        let turns = "supervisor/chat/threads/thr-1/turns";
        let send_turn = ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX;
        assert_eq!(limit(Method::POST, turns), send_turn);
        assert_eq!(limit(Method::GET, turns), 64 * 1024);
        assert_eq!(limit(Method::POST, "supervisor/chat/threads"), 64 * 1024);
        assert_eq!(limit(Method::POST, "supervisor/peer/chat"), 64 * 1024);
        assert_eq!(
            limit(Method::POST, "reference-chat/sess-1/submit"),
            REFERENCE_CHAT_RELAY_BODY_MAX
        );
        // The handler passes the `{*path}` wildcard below `/api/v1/`: a voice upload gets the
        // voice bound, and nothing beside the voice routes does.
        for voice in ["voice/transcribe", "voice/speak", "voice/status"] {
            assert_eq!(limit(Method::POST, voice), VOICE_RELAY_BODY_MAX, "{voice}");
        }
        assert_eq!(limit(Method::POST, "voice/other"), 64 * 1024);
        assert_eq!(
            limit(Method::POST, "supervisor/voice/transcribe"),
            64 * 1024
        );
    }

    #[test]
    fn test_mail_routes_denied_on_plaintext_relay() {
        assert_eq!(MAIL_E2E_ONLY_ROUTES.len(), 4);
        for &(method, parts) in MAIL_E2E_ONLY_ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let path = parts.join("/");
            assert!(!allowed_http_route(&method, &path), "{method} {path}");
        }
    }

    #[test]
    fn test_allowed_http_route_attach() {
        // The axum route is /host/{machine_id}/api/v1/{*path}, so host_http_handler
        // strips the /host/{machine}/api/v1 prefix and passes only the wildcard
        // remainder to allowed_http_route. Live probe on omarchy proved that passing
        // "api/v1/attach" causes production 403 while passing "attach" matches.
        assert!(allowed_http_route(&Method::GET, "attach"));
        assert!(!allowed_http_route(&Method::POST, "attach"));
        assert!(!allowed_http_route(&Method::GET, "attach/../secret"));
        assert!(!allowed_http_route(&Method::GET, "api/v1/attach"));
        assert!(allowed_http_route(&Method::GET, "capabilities"));
    }

    /// WebRTC signalling rides only inside the attach tunnel (D1.4): the plaintext `/host/` path
    /// must not reach the offer route, whatever the method or spelling.
    #[test]
    fn webrtc_offer_route_not_relay_allowlisted() {
        for method in [Method::POST, Method::GET, Method::PUT] {
            assert!(!allowed_http_route(&method, "direct/webrtc/offer"));
            assert!(!allowed_http_route(&method, "direct/webrtc/offer/"));
            assert!(!allowed_http_route(&method, "direct/webrtc"));
        }
        assert!(allowed_http_route(&Method::POST, "direct/offer"));
    }

    #[test]
    fn test_allowed_http_route_admits_push_registration() {
        assert!(allowed_http_route(&Method::POST, "vault/lease"));
        assert!(allowed_http_route(&Method::GET, "vault/revocations/page"));
        assert!(!allowed_http_route(&Method::GET, "vault/lease"));
        assert!(!allowed_http_route(&Method::GET, "vault/revocations"));
        assert!(!allowed_http_route(&Method::POST, "vault/sync/snapshot"));
        assert!(allowed_http_route(&Method::GET, "push/vapid-public-key"));
        for route in [
            "push/subscribe",
            "push/unsubscribe",
            "push/preferences",
            "push/apns",
            "push/apns/unsubscribe",
            "push/test",
            "push/session-mute",
            "push/panel-presence",
        ] {
            assert!(allowed_http_route(&Method::POST, route), "{route}");
            assert!(
                !allowed_http_route(&Method::GET, route),
                "{route} is POST only"
            );
        }
        assert!(!allowed_http_route(&Method::POST, "push/vapid-public-key"));
    }

    #[test]
    fn test_allowed_http_route_admits_resource_reads_only() {
        assert!(allowed_http_route(&Method::GET, "resources"));
        assert!(!allowed_http_route(&Method::POST, "resources"));
        assert!(!allowed_http_route(&Method::GET, "resources/extra"));
    }

    #[test]
    fn test_allowed_http_route_admits_browser_command_post_only() {
        // The host runs a browser command behind its own whitelist and lease guard, so the
        // relay only has to admit the route: refusing it here would make every
        // `ferryx <host> browser ...` fail as a bodyless 403.
        assert!(allowed_http_route(&Method::POST, "browser/command"));
        assert!(!allowed_http_route(&Method::GET, "browser/command"));
        assert!(!allowed_http_route(&Method::DELETE, "browser/command"));
        assert!(!allowed_http_route(&Method::POST, "browser/command/extra"));
        assert!(!allowed_http_route(&Method::POST, "browser"));
        assert!(!allowed_http_route(&Method::POST, "browser/../command"));
    }

    #[test]
    fn test_allowed_http_route_admits_headless_browser_routes() {
        assert!(allowed_http_route(&Method::POST, "browser/sessions"));
        assert!(allowed_http_route(&Method::GET, "browser/sessions"));
        assert!(allowed_http_route(
            &Method::DELETE,
            "browser/sessions/headless-1"
        ));
        assert!(!allowed_http_route(&Method::DELETE, "browser/sessions"));
        assert!(!allowed_http_route(
            &Method::GET,
            "browser/sessions/headless-1"
        ));
        assert!(!allowed_http_route(&Method::DELETE, "browser/sessions/.."));
        assert!(allowed_http_route(&Method::POST, "browser/engine/install"));
        assert!(!allowed_http_route(&Method::GET, "browser/engine/install"));
        assert!(!allowed_http_route(&Method::POST, "browser/engine"));
        assert!(allowed_http_route(&Method::GET, "browser/engine"));
        assert!(!allowed_http_route(
            &Method::POST,
            "browser/engine/install/extra"
        ));
    }

    #[test]
    fn test_allowed_http_route_admits_paired_file_read_and_paste_upload() {
        // Desktop paired clients reach these machine routes through the relay when no
        // direct adapter is up; a refusal here surfaces as a bodyless 403.
        assert!(allowed_http_route(&Method::POST, "workspace/file-read"));
        assert!(allowed_http_route(&Method::POST, "workspace/paste-upload"));
        assert!(allowed_http_route(&Method::POST, "workspace/file-write"));
        assert!(allowed_http_route(&Method::POST, "workspace/file-list"));
        assert!(allowed_http_route(&Method::POST, "workspace/file-mkdir"));
        assert!(!allowed_http_route(&Method::GET, "workspace/file-read"));
        assert!(!allowed_http_route(&Method::GET, "workspace/file-write"));
        assert!(!allowed_http_route(&Method::GET, "workspace/file-list"));
        assert!(!allowed_http_route(&Method::DELETE, "workspace/file-mkdir"));
        assert!(!allowed_http_route(
            &Method::DELETE,
            "workspace/paste-upload"
        ));
        assert!(!allowed_http_route(
            &Method::POST,
            "workspace/file-read/extra"
        ));
        assert!(!allowed_http_route(&Method::POST, "workspace/../file-read"));
        // A phone's worktree file read returns file contents, so it never rides the plaintext
        // proxy; it is reachable only inside the paired E2E channel.
        assert!(!allowed_http_route(
            &Method::POST,
            "workspace/worktree-file-read"
        ));
    }

    #[test]
    fn test_allowed_http_route_admits_workspace_sidebar_read_only() {
        assert!(allowed_http_route(&Method::GET, "workspace/sidebar"));
        assert!(validate_http_query("workspace/sidebar", None).is_ok());
        for method in [Method::POST, Method::DELETE, Method::PUT] {
            assert!(
                !allowed_http_route(&method, "workspace/sidebar"),
                "{method} stays refused"
            );
        }
        assert!(!allowed_http_route(&Method::GET, "workspace/sidebar/extra"));
        assert!(!allowed_http_route(&Method::GET, "workspace/../sidebar"));
    }

    #[test]
    fn paste_upload_chunk_fits_the_forwarded_body_cap() {
        // host_http_handler bounds non-reference-chat bodies at 64 KiB.
        let request = crate::remote::machine_protocol::PasteUploadChunkRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            upload_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f5".into(),
            file_name: "x".repeat(255),
            chunk_index: u32::MAX,
            total_chunks: u32::MAX,
            data: base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                vec![0u8; crate::paired_host::upload::UPLOAD_CHUNK_BYTES],
            ),
            offset: Some(u64::MAX),
            total_bytes: Some(u64::MAX),
        };
        assert!(serde_json::to_vec(&request).unwrap().len() < 64 * 1024);
    }

    #[tokio::test]
    async fn r4_preference_route_not_intercepted_by_websocket() {
        let (base, server) = spawn_test_relay().await;
        let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let response = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap()
                .get(format!(
                    "{}/host/offline/api/v1/terminal/preferences",
                    base.replace("ws://", "http://")
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }))
        .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn r4_browser_discovery_routes_not_intercepted_by_websocket() {
        let (base, server) = spawn_test_relay().await;
        let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
            let http_base = base.replace("ws://", "http://");

            // GET /host/offline/api/v1/browser/sessions must reach host_http_handler and return NOT_FOUND (offline machine)
            // rather than hitting browser_screencast_handler (which would return BAD_REQUEST or UNAUTHORIZED)
            let resp_sessions = client
                .get(format!("{http_base}/host/offline/api/v1/browser/sessions?workspaceId=ws1&worktreeSlug=main"))
                .send().await.unwrap();
            assert_eq!(resp_sessions.status(), StatusCode::NOT_FOUND);

            // GET /host/offline/api/v1/browser/identify must also reach host_http_handler
            let resp_identify = client
                .get(format!("{http_base}/host/offline/api/v1/browser/identify?workspaceId=ws1&worktreeSlug=main"))
                .send().await.unwrap();
            assert_eq!(resp_identify.status(), StatusCode::NOT_FOUND);
        })).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
    #[test]
    fn r4_sustained_admission_and_cancel_cleanup() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
            let state = test_state(vec![]);
            let (base, server) = spawn_test_relay_with_state(state.clone()).await;
            let (generation, mut notices, _grants) = state.register_control_channel("load".into());
            // Exhaust the proxy IP's unauthenticated budget before redeeming
            // valid sessions. Invalid guesses stay limited; issued sessions work.
            for _ in 0..ADMISSION_ATTEMPTS_PER_WINDOW {
                assert_socket_rejected(&base, "/tunnel/data/missing", StatusCode::NOT_FOUND).await;
            }
            assert_socket_rejected(&base, "/tunnel/data/missing", StatusCode::TOO_MANY_REQUESTS).await;
            for window in 0..2 {
                for request in 0..30 {
                    let http = proxy_http(&state, "load", Some(generation), Method::GET,
                        "/api/v1/fs/directories?path=%2Ftmp", HeaderMap::new(), Vec::new());
                    let peer = async {
                        let notice = notices.recv().await.unwrap();
                        let (mut data, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id)).await.unwrap();
                        let bytes = data.next().await.unwrap().unwrap().into_data();
                        assert!(bytes.starts_with(b"GET /api/v1/fs/directories?path=%2Ftmp HTTP/1.1\r\n"));
                        data.send(TMessage::Binary(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec().into())).await.unwrap();
                    };
                    let (response, ()) = timeout(Duration::from_secs(5), async { tokio::join!(http, peer) }).await.unwrap();
                    assert_eq!(response.unwrap().status(), StatusCode::OK, "window={window} request={request}");
                    assert!(state.inner.pending_sessions.lock().is_empty());
                }
                assert!(state.inner.pending_sessions.lock().is_empty());
            }
            let mut waiting = Vec::new();
            for _ in 0..MAX_PENDING_SESSIONS_PER_MACHINE {
                let mut request = Box::pin(state.open_session_channel_at("load", Some(generation)));
                tokio::select! {
                    result = &mut request => panic!("unexpected completion: {:?}", result.err()),
                    notice = timeout(Duration::from_secs(5), notices.recv()) => { notice.unwrap().unwrap(); }
                }
                waiting.push(request);
            }
            assert_eq!(state.open_session_channel_at("load", Some(generation)).await.err(), Some(StatusCode::SERVICE_UNAVAILABLE));
            drop(waiting);
            assert!(state.inner.pending_sessions.lock().is_empty());
            state.unregister_control_channel("load", generation);
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            println!("R4 admission: 60 issued data-channel requests bypass exhausted guess budget; invalid guesses/429; per-machine waiting cap/503; cancellation registry=0");
        })
        }));
        drop(runtime);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    type TestDataSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Reads one proxied request off a daemon-side data socket and answers it.
    async fn answer_one(data: &mut TestDataSocket, expect_prefix: &[u8]) {
        let bytes = timeout(Duration::from_secs(5), data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data();
        assert!(
            bytes.starts_with(expect_prefix),
            "{:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !String::from_utf8_lossy(&bytes)
                .to_ascii_lowercase()
                .contains("connection: close"),
            "relay must request keep-alive"
        );
        data.send(TMessage::Binary(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec()
                .into(),
        ))
        .await
        .unwrap();
    }

    async fn get_via_relay(state: &RelayState, machine: &str, generation: u64) -> StatusCode {
        proxy_http(
            state,
            machine,
            Some(generation),
            Method::GET,
            "/api/v1/capabilities",
            HeaderMap::new(),
            Vec::new(),
        )
        .await
        .unwrap()
        .status()
    }

    // rs-input-screen-r22-1
    #[tokio::test]
    async fn a_forwarded_reference_chat_submit_whose_answer_is_lost_reports_outcome_unknown() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("submit-host".into());
        let path = "/api/v1/reference-chat/sess-1/submit?hostId=h";
        let http = proxy_http(
            &state,
            "submit-host",
            Some(generation),
            Method::POST,
            path,
            HeaderMap::new(),
            br#"{"requestId":"req-1","text":"hi"}"#.to_vec(),
        );
        let peer = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let request = data.next().await.unwrap().unwrap().into_data();
            assert!(request.starts_with(b"POST /api/v1/reference-chat/sess-1/submit"));
            // The host received the submit, then the channel drops before any answer.
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(10), async { tokio::join!(http, peer) })
            .await
            .unwrap();
        let response = response.expect("a lost answer to a forwarded submit is not a bare 502");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(body["error"]["retryable"], false);
        assert_eq!(body["requestId"], "req-1");
        state.unregister_control_channel("submit-host", generation);
        server.abort();
    }

    #[tokio::test]
    async fn a_forwarded_agent_control_send_whose_answer_is_lost_reports_outcome_unknown() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("agent-host".into());
        let path = "/api/v1/agent-control/sessions/s-1/send";
        let http = proxy_http(
            &state,
            "agent-host",
            Some(generation),
            Method::POST,
            path,
            HeaderMap::new(),
            br#"{"text":"hi","requestId":"agent-req-1"}"#.to_vec(),
        );
        let peer = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let request = data.next().await.unwrap().unwrap().into_data();
            assert!(request.starts_with(b"POST /api/v1/agent-control/sessions/s-1/send"));
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(10), async { tokio::join!(http, peer) })
            .await
            .unwrap();
        let response = response.expect("a lost agent-control send is not a bare 502");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(body["error"]["retryable"], false);
        assert_eq!(body["requestId"], "agent-req-1");
        state.unregister_control_channel("agent-host", generation);
        server.abort();
    }

    #[test]
    fn an_encoded_colon_in_an_id_segment_is_admitted_and_other_escapes_are_not() {
        assert!(allowed_http_route(
            &Method::GET,
            "agent-history/daemon-session%3Aabc"
        ));
        assert!(allowed_http_route(
            &Method::POST,
            "reference-chat/daemon-session%3Aabc/acknowledge-outcome"
        ));
        for route in [
            "agent-history/a%2Fb",
            "agent-history/%2e%2e",
            "agent-history/%2E",
            "agent-history/a%20b",
            "agent-history/a%0Ab",
            "agent-history/a%zz",
            "agent-history/a%",
        ] {
            assert!(!allowed_http_route(&Method::GET, route), "{route}");
        }
    }

    #[test]
    fn an_encoded_paired_session_ref_is_admitted_only_on_the_stop_and_answer_routes() {
        let encoded = "https%3A%2F%2Frelay.example%2Fhost%2Fm%3As1";
        let stop = format!("sessions/{encoded}/stop");
        let tap = format!("supervisor/decisions/{encoded}/answer");
        for route in [&stop, &tap] {
            assert!(allowed_http_route(&Method::POST, route), "POST {route}");
            assert!(
                !allowed_http_route(&Method::GET, route),
                "GET {route} stays refused"
            );
            assert!(
                !allowed_http_route(&Method::DELETE, route),
                "DELETE {route} stays refused"
            );
        }
        // The escaped slashes stay inside one segment, so the route is still a mutation.
        assert!(agent_control_mutation(
            &Method::POST,
            &format!("/api/v1/{stop}")
        ));
        assert!(agent_control_mutation(
            &Method::POST,
            &format!("/api/v1/{tap}")
        ));
        assert!(!agent_control_mutation(
            &Method::GET,
            &format!("/api/v1/{stop}")
        ));
        // Escapes are admitted nowhere else, and a bad escape or an encoded dot segment never is.
        for route in [
            format!("agent-control/sessions/{encoded}/stop"),
            format!("sessions/{encoded}"),
            format!("sessions/{encoded}/stop/extra"),
            format!("workspace/{encoded}"),
            "sessions/%2e%2e/stop".to_owned(),
            "sessions/%2E/stop".to_owned(),
            "sessions/%2e%2E/stop".to_owned(),
            "sessions/%/stop".to_owned(),
            "sessions/%zz/stop".to_owned(),
            "sessions/%0a/stop".to_owned(),
            "sessions/%ff/stop".to_owned(),
            "sessions//stop".to_owned(),
            "supervisor/decisions/%2e%2e/answer".to_owned(),
        ] {
            assert!(!allowed_http_route(&Method::POST, &route), "{route}");
        }
        // An unescaped slash in the ref is the old decoded shape: more segments, refused.
        assert!(!allowed_http_route(
            &Method::POST,
            "sessions/https://relay.example/host/m:s1/stop"
        ));
    }

    /// Production-shaped: the request goes through the real relay router, so the encoded ref is
    /// validated from the raw URI path and forwarded to the host byte for byte.
    #[tokio::test]
    async fn a_paired_session_ref_stop_traverses_the_relay_as_one_encoded_segment() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) = state.register_control_channel("m".into());
        state.register_device_token("m", "paired-device-token");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = base.replace("ws://", "http://");
        let tunnel = base.replace("http://", "ws://");
        let encoded = "https%3A%2F%2Frelay.example%2Fhost%2Fm%3As1";
        let url = format!("{base}/host/m/api/v1/sessions/{encoded}/stop");

        // Refused before anything is forwarded: wrong method, and an encoded `..`.
        let get = client.get(&url).send().await.unwrap();
        assert_eq!(get.status(), StatusCode::FORBIDDEN);
        let dots = client
            .post(format!("{base}/host/m/api/v1/sessions/%2e%2e/stop"))
            .send()
            .await
            .unwrap();
        assert_eq!(dots.status(), StatusCode::FORBIDDEN);

        let post = client
            .post(&url)
            .bearer_auth("paired-device-token")
            .header("content-type", "application/json")
            .body("{}")
            .send();
        let peer = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{tunnel}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let request = data.next().await.unwrap().unwrap().into_data();
            let head = String::from_utf8_lossy(&request).into_owned();
            assert!(
                head.starts_with(&format!("POST /api/v1/sessions/{encoded}/stop HTTP/1.1")),
                "forwarded raw, not decoded: {head}"
            );
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(10), async { tokio::join!(post, peer) })
            .await
            .unwrap();
        // The host's reply was lost after delivery: outcome-unknown, so it was a mutation.
        assert_eq!(response.unwrap().status(), StatusCode::CONFLICT);
        state.unregister_control_channel("m", generation);
        server.abort();
    }

    #[test]
    fn structured_chat_routes_cross_the_relay_on_the_hosts_own_route_table() {
        // Every route the client's transport sends (structuredChatRequestRoute) is admitted,
        // with the method the host serves it under.
        for (method, route) in [
            (Method::GET, "structured-chat/sessions"),
            (Method::POST, "structured-chat/sessions"),
            (Method::DELETE, "structured-chat/sessions/s1"),
            (Method::POST, "structured-chat/sessions/s1/turns"),
            (Method::GET, "structured-chat/sessions/s1/history"),
            (Method::GET, "structured-chat/sessions/s1/events"),
            (Method::POST, "structured-chat/sessions/s1/steer"),
            (Method::POST, "structured-chat/sessions/s1/interrupt"),
            (Method::POST, "structured-chat/sessions/s1/rollback"),
            (Method::POST, "structured-chat/sessions/s1/approvals/req-1"),
            (Method::PUT, "structured-chat/sessions/s1/settings"),
            (Method::GET, "structured-chat/sessions/s1/capabilities"),
            (Method::POST, "structured-chat/sessions/s1/clear"),
            (Method::POST, "structured-chat/sessions/s1/compact"),
            (Method::POST, "structured-chat/sessions/s1/resume"),
            (Method::GET, "structured-chat/sessions/s1/commands"),
            (
                Method::POST,
                "structured-chat/sessions/s1/extension-ui/req-1",
            ),
            (Method::GET, "structured-chat/sessions/s1/tree"),
            (Method::POST, "structured-chat/sessions/s1/navigate-tree"),
            (Method::POST, "structured-chat/sessions/s1/fork"),
            (Method::POST, "structured-chat/sessions/s1/clone"),
            (Method::POST, "structured-chat/sessions/s1/edit-message"),
            (Method::PUT, "structured-chat/sessions/s1/name"),
            (Method::GET, "structured-chat/sessions/s1/stats"),
            (Method::POST, "structured-chat/sessions/s1/reload"),
            (Method::GET, "structured-chat/sessions/s1/media/call-1/0"),
            (Method::POST, "structured-chat/sessions/s1/queue/clear"),
            (Method::POST, "structured-chat/sessions/open-for-pane"),
            (
                Method::PUT,
                "structured-chat/sessions/s1/models/preferences",
            ),
        ] {
            assert!(allowed_http_route(&method, route), "{method} {route}");
        }
        // The wrong method, an unknown suffix and a traversal stay refused.
        for (method, route) in [
            (Method::PUT, "structured-chat/sessions"),
            (Method::GET, "structured-chat/sessions/open-for-pane"),
            (Method::POST, "structured-chat/sessions/s1"),
            (Method::GET, "structured-chat/sessions/s1/turns"),
            (Method::DELETE, "structured-chat/sessions/s1/history"),
            (Method::GET, "structured-chat/sessions/s1"),
            (Method::POST, "structured-chat/sessions/s1/secret"),
            (Method::GET, "structured-chat/sessions/../history"),
            (Method::GET, "structured-chat/admin"),
        ] {
            assert!(
                !allowed_http_route(&method, route),
                "{method} {route} must stay refused"
            );
        }
        assert!(validate_http_query(
            "structured-chat/sessions/s1/history",
            Some("after=0&before=9&limit=50")
        )
        .is_ok());
        assert!(
            validate_http_query("structured-chat/sessions/s1/events", Some("after=12")).is_ok()
        );
        assert!(
            validate_http_query("structured-chat/sessions/s1/events", Some("before=12")).is_err()
        );
        assert!(validate_http_query("structured-chat/sessions", Some("cwd=/etc")).is_err());
    }

    #[test]
    fn a_structured_chat_write_is_outcome_unknown_and_the_events_poll_is_not_probed() {
        for path in [
            "/api/v1/structured-chat/sessions",
            "/api/v1/structured-chat/sessions/s1/turns",
            "/api/v1/structured-chat/sessions/s1/steer",
        ] {
            assert!(outcome_unknown_mutation(&Method::POST, path), "{path}");
        }
        assert!(outcome_unknown_mutation(
            &Method::PUT,
            "/api/v1/structured-chat/sessions/s1/settings"
        ));
        assert!(outcome_unknown_mutation(
            &Method::DELETE,
            "/api/v1/structured-chat/sessions/s1"
        ));
        assert!(!outcome_unknown_mutation(
            &Method::GET,
            "/api/v1/structured-chat/sessions/s1/history"
        ));
        // The long-poll keeps the host's full poll window plus a margin, and never rides the
        // pooled channel's 5-second first-byte probe.
        let poll = "/api/v1/structured-chat/sessions/s1/events?after=3";
        assert!(structured_chat_long_poll(&Method::GET, poll));
        assert!(!structured_chat_long_poll(
            &Method::GET,
            "/api/v1/structured-chat/sessions/s1/history?after=3"
        ));
        let budget = structured_chat_budget(&Method::GET, poll).expect("poll budget");
        assert!(budget > crate::structured_chat::store::EVENTS_LONG_POLL_TIMEOUT);
        assert!(budget > POOLED_FIRST_RESPONSE_TIMEOUT);
        // A turn waits on the provider's 120 s request deadline, past the generic 40 s budget.
        let turn =
            structured_chat_budget(&Method::POST, "/api/v1/structured-chat/sessions/s1/turns")
                .expect("turn budget");
        assert!(turn > Duration::from_secs(120));
        assert!(structured_chat_budget(&Method::GET, "/api/v1/sessions").is_none());
    }

    #[test]
    fn agent_control_and_supervisor_routes_join_the_allowlist_without_loosening_it() {
        assert!(allowed_http_route(&Method::GET, "agent-control/sessions"));
        assert!(allowed_http_route(&Method::GET, "agent-control/events"));
        assert!(allowed_http_route(&Method::POST, "agent-control/spawn"));
        assert!(!allowed_http_route(&Method::GET, "agent-control/spawn"));
        assert!(allowed_http_route(
            &Method::GET,
            "agent-control/sessions/s-1"
        ));
        assert!(allowed_http_route(
            &Method::GET,
            "agent-control/sessions/s-1/wait"
        ));
        assert!(allowed_http_route(
            &Method::POST,
            "agent-control/sessions/s-1/send"
        ));
        assert!(allowed_http_route(
            &Method::POST,
            "agent-control/sessions/s-1/answer"
        ));
        assert!(allowed_http_route(
            &Method::POST,
            "agent-control/sessions/s-1/stop"
        ));
        assert!(allowed_http_route(
            &Method::POST,
            "agent-control/sessions/s-1/ack"
        ));
        assert!(!allowed_http_route(
            &Method::GET,
            "agent-control/sessions/s-1/ack"
        ));
        assert!(allowed_http_route(&Method::GET, "supervisor"));
        assert!(allowed_http_route(&Method::POST, "supervisor/pause"));
        // T9: direct stop, decision tap and undo are admitted, and only as POST.
        for route in [
            "sessions/host:pane-1/stop",
            "supervisor/decisions/host:pane-1/answer",
            "supervisor/actions/7/undo",
        ] {
            assert!(allowed_http_route(&Method::POST, route), "POST {route}");
            assert!(
                !allowed_http_route(&Method::GET, route),
                "GET {route} stays refused"
            );
            assert!(
                !allowed_http_route(&Method::DELETE, route),
                "DELETE {route} stays refused"
            );
        }
        // The typed-into-a-pane routes are outcome-unknown mutations; undo is not a keystroke.
        assert!(agent_control_mutation(
            &Method::POST,
            "/api/v1/sessions/host:pane-1/stop"
        ));
        assert!(agent_control_mutation(
            &Method::POST,
            "/api/v1/supervisor/decisions/host:pane-1/answer"
        ));
        assert!(!agent_control_mutation(
            &Method::POST,
            "/api/v1/supervisor/actions/7/undo"
        ));
        assert!(!agent_control_mutation(
            &Method::GET,
            "/api/v1/sessions/host:pane-1/stop"
        ));
        // Supervisor bot management: each verb as POST only, the list as GET.
        assert!(allowed_http_route(&Method::GET, "supervisor/bots"));
        for route in [
            "supervisor/bots",
            "supervisor/bots/unhost",
            "supervisor/bots/work/rename",
            "supervisor/bots/work/host",
            "supervisor/bots/work/move",
            "supervisor/bots/work/delete",
        ] {
            assert!(allowed_http_route(&Method::POST, route), "POST {route}");
            assert!(!allowed_http_route(&Method::DELETE, route), "{route}");
        }
        for route in ["supervisor/bots/work", "supervisor/bots/work/release"] {
            assert!(!allowed_http_route(&Method::POST, route), "POST {route}");
        }
        assert!(!allowed_http_route(
            &Method::GET,
            "supervisor/bots/work/host"
        ));
        assert!(allowed_http_route(&Method::POST, "supervisor/start"));
        assert!(allowed_http_route(&Method::POST, "supervisor/request"));
        assert!(allowed_http_route(&Method::GET, "supervisor/conversation"));
        assert!(allowed_http_route(&Method::GET, "supervisor/prs"));
        assert!(!allowed_http_route(&Method::POST, "supervisor/prs"));
        assert!(allowed_http_route(&Method::GET, "supervisor/memory"));
        assert!(allowed_http_route(&Method::POST, "supervisor/memory"));
        for route in ["observe", "release-to", "fence", "lane-lifecycle"] {
            assert!(
                allowed_http_route(&Method::POST, &format!("supervisor/{route}")),
                "POST supervisor/{route} is a lease daemon route"
            );
        }
        assert!(
            validate_http_query("supervisor/conversation", Some("projectId=p&after=3")).is_ok()
        );
        assert!(validate_http_query(
            "supervisor/conversation",
            Some("projectId=p&after=3&supervisorId=work")
        )
        .is_ok());
        for path in [
            "supervisor",
            "supervisor/panel",
            "supervisor/prs",
            "supervisor/setup",
            "supervisor/memory",
            "supervisor/request",
            "supervisor/chat/threads",
            "supervisor/chat/threads/t1/events",
            "supervisor/runtime-stamps",
            "supervisor/memories",
            "supervisor/transcript",
        ] {
            assert!(
                validate_http_query(path, Some("supervisorId=work")).is_ok(),
                "{path} must allow ?supervisorId="
            );
        }
        assert!(validate_http_query("supervisor/conversation", Some("actor=x")).is_err());
        assert!(validate_http_query("supervisor/request", Some("actor=x")).is_err());
        for (method, path) in [
            (Method::GET, "reference-chat/session-1"),
            (Method::GET, "reference-chat/x/secret"),
            (Method::GET, "workspace/file-read"),
            (Method::POST, "admin"),
            (Method::DELETE, "agent-control/sessions/s-1"),
            (Method::GET, "agent-control/sessions/s-1/send"),
            (Method::DELETE, "supervisor"),
            (Method::POST, "supervisor"),
            (Method::GET, "supervisor/pause"),
            (Method::GET, "supervisor/start"),
            (Method::POST, "supervisor/x/y"),
            (Method::GET, "supervisor/x/y"),
            (Method::POST, "supervisor/lane-1/pause"),
            (Method::GET, "supervisor/request"),
            (Method::DELETE, "supervisor/memory"),
            (Method::POST, "supervisor/conversation"),
            (Method::POST, "supervisor/request/x"),
            // The checkpoint carries tokens; it never rides the plaintext proxied route.
            (Method::GET, "supervisor/checkpoint"),
            (Method::POST, "supervisor/checkpoint"),
            (Method::GET, "supervisor/observe"),
            (Method::GET, "supervisor/lane-lifecycle"),
            (Method::GET, "supervisor/fence"),
            (Method::POST, "supervisor/lease"),
            (Method::POST, "supervisor/move/x"),
        ] {
            assert!(
                !allowed_http_route(&method, path),
                "{method} {path} stays refused"
            );
        }
        assert!(validate_http_query("agent-control/events", Some("after=3")).is_ok());
        assert!(
            validate_http_query("agent-control/events", Some("after=3&instance=run-a")).is_ok()
        );
        assert!(
            validate_http_query("agent-control/events", Some("after=3&unknown=run-a")).is_err()
        );
        assert!(validate_http_query("agent-control/events", Some("secret=1")).is_err());
        assert!(validate_http_query(
            "agent-control/sessions/s-1/wait",
            Some("until=idle&after=1&instance=run-a&timeoutMs=1000&revision=rev")
        )
        .is_ok());
        assert!(!agent_control_mutation(
            &Method::GET,
            "/api/v1/agent-control/events"
        ));
        assert!(!agent_control_mutation(
            &Method::GET,
            "/api/v1/agent-control/sessions/s-1/wait?timeoutMs=1000"
        ));
        assert!(agent_control_mutation(
            &Method::POST,
            "/api/v1/agent-control/sessions/s-1/answer"
        ));
        assert!(reference_chat_mutation(
            &Method::POST,
            "/api/v1/reference-chat/sess-1/submit"
        ));
    }

    async fn reference_chat_partial_response_case(method: Method, suffix: &str, partial: &[u8]) {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("r23-partial-host".into());
        let path = format!("/api/v1/reference-chat/sess-1/{suffix}?hostId=h");
        let mutation = method == Method::POST;
        let expected_prefix = format!("{method} {path} HTTP/1.1\r\n");
        let http = proxy_http(
            &state,
            "r23-partial-host",
            Some(generation),
            method,
            &path,
            HeaderMap::new(),
            br#"{"requestId":"req-r23-partial","params":{}}"#.to_vec(),
        );
        let peer = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id,
            ))
            .await
            .unwrap();
            let request = data.next().await.unwrap().unwrap().into_data();
            assert!(request.starts_with(expected_prefix.as_bytes()));
            data.send(TMessage::Binary(partial.to_vec().into()))
                .await
                .unwrap();
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(10), async { tokio::join!(http, peer) })
            .await
            .unwrap();
        if mutation {
            let response = response.expect("a truncated mutation response is typed uncertainty");
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(body["ok"], false);
            assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
            assert_eq!(body["error"]["retryable"], false);
            assert_eq!(body["requestId"], "req-r23-partial");
        } else {
            assert_eq!(response.err(), Some(StatusCode::BAD_GATEWAY));
        }
        assert!(
            notices.try_recv().is_err(),
            "a partially answered request is never replayed"
        );
        assert!(state.inner.pending_sessions.lock().is_empty());
        state.unregister_control_channel("r23-partial-host", generation);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn r23_truncated_reference_chat_mutations_report_outcome_unknown() {
        for suffix in ["submit", "stop", "answer", "control"] {
            for partial in [
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n".as_slice(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"ok\":true".as_slice(),
            ] {
                reference_chat_partial_response_case(Method::POST, suffix, partial).await;
            }
        }
    }

    #[tokio::test]
    async fn r23_truncated_reference_chat_read_remains_bad_gateway() {
        reference_chat_partial_response_case(
            Method::GET,
            "screen",
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"text\":",
        )
        .await;
    }

    /// rs-files-routes-8: a staged-file preview is base64 of up to ATTACHMENT_MAX_FILE_BYTES,
    /// so the relay must return a reference-chat response well past the generic 8 MiB bound.
    #[tokio::test]
    async fn a_reference_chat_file_preview_larger_than_the_generic_cap_is_relayed() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("preview-host".into());
        let body = vec![b'A'; 11 * 1024 * 1024];
        let path = "/api/v1/reference-chat/sess-1/files/att-1?hostId=h";
        // The body is read while the host sends it: a streamed body only flows while it is read.
        let http = async {
            let response = proxy_http(
                &state,
                "preview-host",
                Some(generation),
                Method::GET,
                path,
                HeaderMap::new(),
                Vec::new(),
            )
            .await?;
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            Ok::<_, StatusCode>((status, body.len()))
        };
        let peer = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let request = data.next().await.unwrap().unwrap().into_data();
            assert!(request.starts_with(b"GET /api/v1/reference-chat/sess-1/files/att-1"));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            // The relay may hang up mid-body when it refuses the response; that refusal is what
            // the status assertion below reports, so a send error here only ends the upload.
            let _ = data.send(TMessage::Binary(head.into_bytes().into())).await;
            for chunk in body.chunks(MAX_MESSAGE_SIZE) {
                if data
                    .send(TMessage::Binary(chunk.to_vec().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            data
        };
        let (response, _data) =
            timeout(Duration::from_secs(30), async { tokio::join!(http, peer) })
                .await
                .unwrap();
        assert_eq!(
            response,
            Ok((StatusCode::OK, body.len())),
            "an 11 MB reference-chat preview must be relayed, not refused"
        );
        state.unregister_control_channel("preview-host", generation);
        server.abort();
    }

    // `FERRYX_RELAY_STREAM_HTTP` is process-global: tests that rely on streaming hold this for
    // reading, and the kill-switch test holds it for writing while it flips the variable.
    static STREAM_HTTP_ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

    /// Accepts the next data channel the relay asks for and reads the proxied request off it.
    async fn accept_proxied_request(
        base: &str,
        notices: &mut mpsc::Receiver<IncomingSessionNotice>,
        expect_prefix: &[u8],
    ) -> (TestDataSocket, String) {
        let notice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .unwrap()
            .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let request = timeout(Duration::from_secs(5), data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data();
        assert!(
            request.starts_with(expect_prefix),
            "{:?}",
            String::from_utf8_lossy(&request)
        );
        (data, notice.session_id)
    }

    async fn send_wire(data: &mut TestDataSocket, bytes: &[u8]) {
        data.send(TMessage::Binary(bytes.to_vec().into()))
            .await
            .unwrap();
    }

    async fn get_path(
        state: &RelayState,
        machine: &str,
        generation: u64,
        path: &str,
    ) -> Result<Response, StatusCode> {
        proxy_http(
            state,
            machine,
            Some(generation),
            Method::GET,
            path,
            HeaderMap::new(),
            Vec::new(),
        )
        .await
    }

    fn pattern_body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn identity_head(len: usize) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\n\r\n")
    }

    /// Resolves once the relay has dropped its end of a data channel.
    async fn until_relay_hangs_up(data: &mut TestDataSocket) {
        timeout(Duration::from_secs(10), async {
            loop {
                match data.next().await {
                    None | Some(Err(_)) | Some(Ok(TMessage::Close(_))) => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await
        .expect("the relay must drop the channel");
    }

    fn pooled(state: &RelayState, machine: &str) -> usize {
        state
            .inner
            .data_pool
            .lock()
            .get(machine)
            .map_or(0, Vec::len)
    }

    #[tokio::test]
    async fn streamed_response_first_chunk_reaches_client_before_upstream_finishes() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("stream-first".into());
        let body = pattern_body(1024 * 1024);
        let first_len = 32 * 1024;
        let (response, mut data) = tokio::join!(
            get_path(&state, "stream-first", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
                send_wire(&mut data, &body[..first_len]).await;
                data
            }
        );
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            body.len().to_string().as_str()
        );
        let mut stream = response.into_body().into_data_stream();
        // Only the head and the first chunk were sent, so the client reads that chunk now.
        let mut received = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the first chunk must arrive before the host finishes")
            .unwrap()
            .unwrap()
            .to_vec();
        assert_eq!(received[..], body[..received.len()]);
        // The gate opens: the host sends the rest only now.
        let rest = async {
            for chunk in body[first_len..].chunks(MAX_MESSAGE_SIZE) {
                send_wire(&mut data, chunk).await;
            }
        };
        let read = async {
            while let Some(piece) = stream.next().await {
                received.extend_from_slice(&piece.unwrap());
            }
        };
        timeout(Duration::from_secs(10), async { tokio::join!(rest, read) })
            .await
            .unwrap();
        assert_eq!(received, body);
        server.abort();
    }

    #[tokio::test]
    async fn streamed_chunked_and_identity_bodies_match_buffered_bytes() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let body = pattern_body(300 * 1024);
        let mut identity = identity_head(body.len()).into_bytes();
        identity.extend_from_slice(&body);
        let mut chunked = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for piece in body.chunks(7000) {
            chunked.extend_from_slice(format!("{:x};ext=1\r\n", piece.len()).as_bytes());
            chunked.extend_from_slice(piece);
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\nX-Trailer: 1\r\n\r\n");
        for (machine, wire, declares_length) in [
            ("match-identity", identity, true),
            ("match-chunked", chunked, false),
        ] {
            let buffered = parse_http_response(&wire, false, true).unwrap().unwrap();
            let buffered = to_bytes(buffered.into_body(), usize::MAX).await.unwrap();
            assert_eq!(buffered[..], body[..]);
            let (generation, mut notices, _grants) = state.register_control_channel(machine.into());
            let head_end = find_from(&wire, 0, b"\r\n\r\n").unwrap() + 4;
            let read = async {
                let response = get_path(&state, machine, generation, "/api/v1/capabilities")
                    .await
                    .unwrap();
                assert_eq!(
                    response.headers().contains_key(header::CONTENT_LENGTH),
                    declares_length
                );
                to_bytes(response.into_body(), usize::MAX).await.unwrap()
            };
            let peer = async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, &wire[..head_end + 100]).await;
                // Odd message boundaries split chunk-size lines and chunk terminators.
                for piece in wire[head_end + 100..].chunks(5000) {
                    send_wire(&mut data, piece).await;
                }
                data
            };
            let (streamed, _data) =
                timeout(Duration::from_secs(10), async { tokio::join!(read, peer) })
                    .await
                    .unwrap();
            assert_eq!(
                streamed, buffered,
                "{machine}: streamed bytes differ from buffered bytes"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn streamed_body_over_cap_aborts_and_never_pools() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) = state.register_control_channel("over-cap".into());
        let read = async {
            let response = get_path(&state, "over-cap", generation, "/api/v1/capabilities")
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            to_bytes(response.into_body(), usize::MAX).await
        };
        let peer = async {
            let (mut data, _) =
                accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
            send_wire(
                &mut data,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await;
            let piece = vec![b'x'; 60 * 1024];
            let mut frame = format!("{:x}\r\n", piece.len()).into_bytes();
            frame.extend_from_slice(&piece);
            frame.extend_from_slice(b"\r\n");
            for _ in 0..MAX_HTTP_SIZE / piece.len() + 4 {
                if data
                    .send(TMessage::Binary(frame.clone().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            data
        };
        let (body, _data) = timeout(Duration::from_secs(30), async { tokio::join!(read, peer) })
            .await
            .unwrap();
        assert!(
            body.is_err(),
            "a body past the cap must abort, not end cleanly"
        );
        assert_eq!(pooled(&state, "over-cap"), 0);
        server.abort();
    }

    #[tokio::test]
    async fn declared_length_over_cap_is_502_before_streaming() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("declared-cap".into());
        let (response, _data) = tokio::join!(
            get_path(&state, "declared-cap", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, identity_head(MAX_HTTP_SIZE + 1).as_bytes()).await;
                data
            }
        );
        assert_eq!(response.err(), Some(StatusCode::BAD_GATEWAY));
        assert_eq!(pooled(&state, "declared-cap"), 0);
        server.abort();
    }

    #[tokio::test]
    async fn client_drop_mid_body_drops_socket_not_pooled() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("client-drop".into());
        let body = pattern_body(1024 * 1024);
        let (response, mut data) = tokio::join!(
            get_path(&state, "client-drop", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
                send_wire(&mut data, &body[..32 * 1024]).await;
                data
            }
        );
        assert_eq!(response.as_ref().unwrap().status(), StatusCode::OK);
        drop(response);
        until_relay_hangs_up(&mut data).await;
        assert_eq!(pooled(&state, "client-drop"), 0);
        server.abort();
    }

    #[tokio::test]
    async fn clean_streamed_response_returns_socket_to_pool_and_reuses_it() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("stream-reuse".into());
        let body = pattern_body(128 * 1024);
        let (response, mut data) = tokio::join!(
            get_path(&state, "stream-reuse", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                let mut wire = identity_head(body.len()).into_bytes();
                wire.extend_from_slice(&body[..1000]);
                send_wire(&mut data, &wire).await;
                for chunk in body[1000..].chunks(MAX_MESSAGE_SIZE) {
                    send_wire(&mut data, chunk).await;
                }
                data
            }
        );
        let received = to_bytes(response.unwrap().into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(received[..], body[..]);
        // The body's clean end is only signalled after the pump returned the channel.
        assert_eq!(pooled(&state, "stream-reuse"), 1);
        let (status, ()) = tokio::join!(
            get_via_relay(&state, "stream-reuse", generation),
            answer_one(&mut data, b"GET /api/v1/capabilities HTTP/1.1\r\n")
        );
        assert_eq!(status, StatusCode::OK);
        assert!(
            notices.try_recv().is_err(),
            "the reused request must not open a channel"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unanswered_pooled_get_still_replays_on_fresh_channel() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("stream-replay".into());
        let (status, mut idle) =
            tokio::join!(get_via_relay(&state, "stream-replay", generation), async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                data.send(TMessage::Binary(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
                        .to_vec()
                        .into(),
                ))
                .await
                .unwrap();
                data
            });
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pooled(&state, "stream-replay"), 1);
        // The pooled channel dies while idle, before any response byte of the next request.
        idle.close(None).await.unwrap();
        let body = pattern_body(256 * 1024);
        let read = async {
            let response = get_path(&state, "stream-replay", generation, "/api/v1/capabilities")
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            to_bytes(response.into_body(), usize::MAX).await.unwrap()
        };
        let fresh = async {
            let (mut data, _) =
                accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
            send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
            for chunk in body.chunks(MAX_MESSAGE_SIZE) {
                send_wire(&mut data, chunk).await;
            }
            data
        };
        let (received, _fresh) =
            timeout(Duration::from_secs(10), async { tokio::join!(read, fresh) })
                .await
                .unwrap();
        assert_eq!(received[..], body[..]);
        assert_eq!(
            pooled(&state, "stream-replay"),
            1,
            "the fresh channel is pooled after its clean end"
        );
        server.abort();
    }

    #[tokio::test]
    async fn reference_chat_mutation_stays_buffered_and_outcome_unknown() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("mutation-buffered".into());
        let path = "/api/v1/reference-chat/sess-1/submit?hostId=h";
        let http = proxy_http(
            &state,
            "mutation-buffered",
            Some(generation),
            Method::POST,
            path,
            HeaderMap::new(),
            br#"{"requestId":"req-buffered","text":"hi"}"#.to_vec(),
        );
        let peer = async {
            let (mut data, _) = accept_proxied_request(
                &base,
                &mut notices,
                b"POST /api/v1/reference-chat/sess-1/submit",
            )
            .await;
            // A body that streaming would start forwarding at once, then the channel is lost.
            send_wire(
                &mut data,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok",
            )
            .await;
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(10), async { tokio::join!(http, peer) })
            .await
            .unwrap();
        let response = response.expect("a lost mutation answer is typed uncertainty");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(body["requestId"], "req-buffered");
        server.abort();
    }

    #[tokio::test]
    async fn head_phase_timeout_keeps_relay_stage_header() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("head-timeout".into());
        let http_fut = get_path(
            &state,
            "head-timeout",
            generation,
            "/api/v1/workspace/projects",
        );
        tokio::pin!(http_fut);
        let accepted =
            accept_proxied_request(&base, &mut notices, b"GET /api/v1/workspace/projects");
        let (mut data, _) = tokio::select! {
            res = &mut http_fut => panic!("completed prematurely: {:?}", res.map(|r| r.status())),
            accepted = accepted => accepted,
        };
        // The head never completes: no blank line ends it.
        let partial = send_wire(&mut data, b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n");
        tokio::select! {
            res = &mut http_fut => panic!("completed prematurely: {:?}", res.map(|r| r.status())),
            () = partial => {}
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(41)).await;
        let res = http_fut.await.expect("a stage timeout is a response");
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            res.headers()
                .get(RELAY_STAGE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT)
        );
        server.abort();
    }

    #[tokio::test]
    async fn filtered_headers_identical_in_streamed_mode() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("stream-headers".into());
        let body = pattern_body(100 * 1024);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: a=b\r\nClear-Site-Data: \"*\"\r\nService-Worker-Allowed: /\r\nCache-Control: public\r\nConnection: x-hop\r\nX-Hop: 1\r\nX-Keep: yes\r\nX-Keep: twice\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut wire = head.clone().into_bytes();
        wire.extend_from_slice(&body);
        let buffered = parse_http_response(&wire, false, true).unwrap().unwrap();
        let (response, _data) = tokio::join!(
            get_path(&state, "stream-headers", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, head.as_bytes()).await;
                for chunk in body.chunks(MAX_MESSAGE_SIZE) {
                    send_wire(&mut data, chunk).await;
                }
                data
            }
        );
        let response = response.unwrap();
        let mut streamed = response.headers().clone();
        assert_eq!(
            streamed.remove(header::CONTENT_LENGTH).unwrap(),
            body.len().to_string().as_str(),
            "a streamed identity body forwards its length"
        );
        assert_eq!(&streamed, buffered.headers());
        assert_eq!(streamed["content-type"], "text/plain");
        assert!(!streamed.contains_key("x-hop") && !streamed.contains_key("set-cookie"));
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap()[..],
            body[..]
        );
        server.abort();
    }

    #[tokio::test]
    async fn stream_kill_switch_restores_buffered_mode() {
        let _env = STREAM_HTTP_ENV_LOCK.write().await;
        // Head plus part of a body, then the host is gone: a buffered relay answers 502, a
        // streaming relay has already answered 200 and aborts the body.
        async fn truncated(
            state: &RelayState,
            base: &str,
            machine: &str,
        ) -> Result<Response, StatusCode> {
            let (generation, mut notices, _grants) = state.register_control_channel(machine.into());
            let (response, ()) = tokio::join!(
                get_path(state, machine, generation, "/api/v1/capabilities"),
                async {
                    let (mut data, _) =
                        accept_proxied_request(base, &mut notices, b"GET /api/v1/capabilities")
                            .await;
                    let mut wire = identity_head(200 * 1024).into_bytes();
                    wire.extend_from_slice(&[b'x'; 1000]);
                    send_wire(&mut data, &wire).await;
                    data.close(None).await.unwrap();
                }
            );
            response
        }
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        unsafe {
            std::env::set_var("FERRYX_RELAY_STREAM_HTTP", "0");
        }
        let buffered = truncated(&state, &base, "kill-switch-off").await;
        unsafe {
            std::env::remove_var("FERRYX_RELAY_STREAM_HTTP");
        }
        assert_eq!(buffered.err(), Some(StatusCode::BAD_GATEWAY));
        let streamed = truncated(&state, &base, "kill-switch-on").await.unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert!(to_bytes(streamed.into_body(), usize::MAX).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn streamed_body_closes_on_suspension_reason() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("stream-suspend".into());
        let body = pattern_body(1024 * 1024);
        let (response, (mut data, session_id)) = tokio::join!(
            get_path(&state, "stream-suspend", generation, "/api/v1/capabilities"),
            async {
                let (mut data, session_id) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
                send_wire(&mut data, &body[..32 * 1024]).await;
                (data, session_id)
            }
        );
        let mut stream = response.unwrap().into_body().into_data_stream();
        timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let signal = state
            .inner
            .pending_sessions
            .lock()
            .get(&session_id)
            .map(|entry| Arc::clone(&entry.suspension))
            .expect("the streaming body keeps its session registered");
        signal.send_replace(Some(SUSPENSION_REASON.to_string()));
        until_relay_hangs_up(&mut data).await;
        let ended = timeout(Duration::from_secs(5), async {
            loop {
                match stream.next().await {
                    Some(Ok(_)) => {}
                    other => break other,
                }
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(ended, Some(Err(_))),
            "a suspended body must abort, not end cleanly"
        );
        assert_eq!(pooled(&state, "stream-suspend"), 0);
        server.abort();
    }

    // The client's queue is already full of earlier pieces, so the next piece waits on it. The
    // paused clock would reach TRANSFER_TIMEOUT if the wait ignored the suspension or deadline.
    #[tokio::test(start_paused = true)]
    async fn streamed_body_stops_on_suspension_mid_body() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(Bytes::from_static(b"earlier piece")).unwrap();
        let (signal, mut suspension) = watch::channel(None);
        let deadline = tokio::time::Instant::now() + STREAMED_BODY_DEADLINE;
        let started = tokio::time::Instant::now();
        // join! polls the send first, so the suspension arrives while it waits on the queue.
        let (sent, ()) = tokio::join!(
            send_body_piece(
                &tx,
                Bytes::from_static(b"next piece"),
                &mut suspension,
                deadline,
            ),
            async {
                signal.send_replace(Some(SUSPENSION_REASON.to_string()));
            }
        );
        assert_eq!(sent, Err(STREAMED_BODY_SUSPENDED));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn streamed_body_stops_at_deadline_mid_body() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(Bytes::from_static(b"earlier piece")).unwrap();
        let (_signal, mut suspension) = watch::channel(None);
        let started = tokio::time::Instant::now();
        let remaining = TRANSFER_TIMEOUT / 3;
        let sent = send_body_piece(
            &tx,
            Bytes::from_static(b"next piece"),
            &mut suspension,
            started + remaining,
        )
        .await;
        assert_eq!(sent, Err(STREAMED_BODY_DEADLINE_PASSED));
        let elapsed = started.elapsed();
        assert!(
            elapsed >= remaining && elapsed < TRANSFER_TIMEOUT,
            "{elapsed:?}"
        );
    }

    #[tokio::test]
    async fn slow_client_send_timeout_aborts_without_pooling() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("slow-client".into());
        let body = pattern_body(4 * 1024 * 1024);
        let (response, data) = tokio::join!(
            get_path(&state, "slow-client", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
                data
            }
        );
        // The client never reads, so the pump fills its queue and waits on it.
        let response = response.unwrap();
        let (mut sink, mut hangup) = data.split();
        let sender = tokio::spawn(async move {
            for chunk in body.chunks(MAX_MESSAGE_SIZE) {
                if sink
                    .send(TMessage::Binary(chunk.to_vec().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        // Real time on purpose: under a paused clock the runtime can jump past the bound before
        // it delivers the hang-up the pump's timeout caused.
        let closed = timeout(TRANSFER_TIMEOUT + Duration::from_secs(15), async {
            loop {
                match hangup.next().await {
                    None | Some(Err(_)) | Some(Ok(TMessage::Close(_))) => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "a client that stops reading must not pin the channel"
        );
        assert_eq!(pooled(&state, "slow-client"), 0);
        assert!(to_bytes(response.into_body(), usize::MAX).await.is_err());
        sender.abort();
        server.abort();
    }

    #[tokio::test]
    async fn small_complete_response_returned_buffered_and_pooled() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("small-buffered".into());
        let body = pattern_body(1000);
        let (response, _data) = tokio::join!(
            get_path(&state, "small-buffered", generation, "/api/v1/capabilities"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/capabilities").await;
                // The head and the body arrive in separate messages.
                send_wire(&mut data, identity_head(body.len()).as_bytes()).await;
                send_wire(&mut data, &body).await;
                data
            }
        );
        let response = response.unwrap();
        // Pooled before the body is read: a caller that drops it unread leaks nothing.
        assert_eq!(pooled(&state, "small-buffered"), 1);
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap()[..],
            body[..]
        );
        server.abort();
    }

    #[tokio::test]
    async fn device_token_check_returns_pooled_channel() {
        let _env = STREAM_HTTP_ENV_LOCK.read().await;
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) =
            state.register_control_channel("token-pool".into());
        let devices = br#"[{"id":"d1","name":"phone"}]"#;
        let (authorized, _data) = tokio::join!(
            state.authorize_device_token("token-pool", "fresh-device-token"),
            async {
                let (mut data, _) =
                    accept_proxied_request(&base, &mut notices, b"GET /api/v1/devices").await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    devices.len()
                );
                send_wire(&mut data, head.as_bytes()).await;
                send_wire(&mut data, devices).await;
                data
            }
        );
        assert_eq!(authorized, Ok(true));
        assert_eq!(
            pooled(&state, "token-pool"),
            1,
            "the status-only check must not leak the channel"
        );
        server.abort();
    }

    #[tokio::test]
    async fn data_channel_is_reused_across_http_requests() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) = state.register_control_channel("pool".into());
        let first = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            answer_one(&mut data, b"GET /api/v1/capabilities HTTP/1.1\r\n").await;
            data
        };
        let (status, mut data) = tokio::join!(get_via_relay(&state, "pool", generation), first);
        assert_eq!(status, StatusCode::OK);
        for _ in 0..3 {
            let (status, ()) = tokio::join!(
                get_via_relay(&state, "pool", generation),
                answer_one(&mut data, b"GET /api/v1/capabilities HTTP/1.1\r\n")
            );
            assert_eq!(status, StatusCode::OK);
        }
        assert!(
            notices.try_recv().is_err(),
            "reused requests must not allocate new data channels"
        );
        assert!(state.inner.pending_sessions.lock().is_empty());
        state.unregister_control_channel("pool", generation);
        assert!(state
            .inner
            .data_pool
            .lock()
            .get("pool")
            .is_none_or(Vec::is_empty));
        server.abort();
    }

    #[tokio::test]
    async fn dead_pooled_channel_falls_back_and_mutations_never_reuse() {
        async fn fresh(
            base: &str,
            notices: &mut mpsc::Receiver<IncomingSessionNotice>,
            prefix: &[u8],
        ) -> TestDataSocket {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            answer_one(&mut data, prefix).await;
            data
        }
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) = state.register_control_channel("pool".into());
        let (status, mut data) = tokio::join!(
            get_via_relay(&state, "pool", generation),
            fresh(
                &base,
                &mut notices,
                b"GET /api/v1/capabilities HTTP/1.1\r\n"
            )
        );
        assert_eq!(status, StatusCode::OK);
        // The daemon side of the pooled channel goes away while idle.
        data.close(None).await.unwrap();
        let (status, _replacement) = tokio::join!(
            get_via_relay(&state, "pool", generation),
            fresh(
                &base,
                &mut notices,
                b"GET /api/v1/capabilities HTTP/1.1\r\n"
            )
        );
        assert_eq!(
            status,
            StatusCode::OK,
            "a dead idle channel must be replaced transparently"
        );
        assert_eq!(state.inner.data_pool.lock()["pool"].len(), 1);
        // A POST must never be sent on an idle channel it might have to replay.
        let post = proxy_http(
            &state,
            "pool",
            Some(generation),
            Method::POST,
            "/api/v1/sessions",
            HeaderMap::new(),
            b"{}".to_vec(),
        );
        let (response, _second) = tokio::join!(
            post,
            fresh(&base, &mut notices, b"POST /api/v1/sessions HTTP/1.1\r\n")
        );
        assert_eq!(response.unwrap().status(), StatusCode::OK);
        assert_eq!(state.inner.data_pool.lock()["pool"].len(), 2);
        // A reconnected control generation must not inherit the old channels.
        let (_newer, _rx, _g) = state.register_control_channel("pool".into());
        assert!(state.take_pooled_data("pool", None).is_none());
        server.abort();
    }

    #[test]
    fn chunked_transfer_coding_is_matched_case_insensitively() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let parsed = parse_http_response(raw, false, false).unwrap().unwrap();
        assert_eq!(parsed.status(), StatusCode::OK);
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding:  CHUNKED \r\n\r\n0\r\n\r\n";
        assert!(parse_http_response(raw, false, false).unwrap().is_some());
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n";
        assert_eq!(
            parse_http_response(raw, false, false).err(),
            Some(StatusCode::BAD_GATEWAY)
        );
    }

    #[test]
    fn informational_responses_are_skipped_but_bounded() {
        let final_response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let mut one = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
        one.extend_from_slice(final_response);
        let parsed = parse_http_response(&one, false, false).unwrap().unwrap();
        assert_eq!(parsed.status(), StatusCode::OK);
        let mut many = b"HTTP/1.1 100 Continue\r\n\r\n".repeat(50);
        many.extend_from_slice(final_response);
        assert_eq!(
            parse_http_response(&many, false, false).err(),
            Some(StatusCode::BAD_GATEWAY)
        );
    }

    #[tokio::test]
    async fn a_silent_pooled_channel_falls_through_to_a_fresh_one() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) = state.register_control_channel("pool".into());
        let first = async {
            let notice = notices.recv().await.unwrap();
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            answer_one(&mut data, b"GET /api/v1/capabilities HTTP/1.1\r\n").await;
            data
        };
        let (status, mut silent) = tokio::join!(get_via_relay(&state, "pool", generation), first);
        assert_eq!(status, StatusCode::OK);
        // The pooled channel stays open but never answers (a NAT dropped it): the request
        // reaches it, then the relay must give up quickly and open a fresh channel.
        let request = get_via_relay(&state, "pool", generation);
        tokio::pin!(request);
        let seen = tokio::select! {
            status = &mut request => panic!("answered before reaching the pooled channel: {status}"),
            frame = silent.next() => frame.unwrap().unwrap(),
        };
        assert!(seen
            .into_data()
            .starts_with(b"GET /api/v1/capabilities HTTP/1.1\r\n"));
        tokio::time::pause();
        let notice = tokio::select! {
            status = &mut request => panic!("no fresh channel was opened: {status}"),
            notice = notices.recv() => notice.unwrap(),
        };
        tokio::time::resume();
        let fresh = async {
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            answer_one(&mut data, b"GET /api/v1/capabilities HTTP/1.1\r\n").await;
            data
        };
        let (status, _fresh) = tokio::join!(request, fresh);
        assert_eq!(status, StatusCode::OK);
        drop(silent);
        server.abort();
    }

    #[test]
    fn only_exactly_framed_keep_alive_responses_are_reusable() {
        assert!(response_is_reusable(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            false
        ));
        assert!(response_is_reusable(
            b"HTTP/1.1 204 No Content\r\n\r\n",
            false
        ));
        assert!(response_is_reusable(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n",
            true
        ));
        assert!(!response_is_reusable(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}",
            false
        ));
        assert!(!response_is_reusable(
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            false
        ));
        assert!(!response_is_reusable(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            false
        ));
        assert!(!response_is_reusable(b"HTTP/1.1 200 OK\r\n\r\nbody", false));
        assert!(!response_is_reusable(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}extra",
            false
        ));
    }

    /// Fed one byte at a time, the framing tracker must never hold back a response the parser
    /// already accepts, or a round trip would wait for bytes that never come.
    #[test]
    fn response_progress_never_withholds_a_complete_response() {
        let cases: &[(&[u8], bool)] = &[
            (b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello", false),
            (b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n", false),
            (b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n", true),
            (b"HTTP/1.1 204 No Content\r\n\r\n", false),
            (b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", false),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nwiki\r\n5;ext=1\r\npedia\r\n0\r\n\r\n", false),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\nContent-Length: 3\r\n\r\n3\r\nabc\r\n0\r\nX-Trailer: 1\r\n\r\n", false),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nzz", false),
            (b"HTTP/1.1 101 Switching Protocols\r\n\r\n", false),
            (b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n", false),
        ];
        for &(response, head) in cases {
            let mut progress = ResponseProgress::default();
            for end in 1..=response.len() {
                let prefix = &response[..end];
                let parsed = parse_http_response_within(prefix, head, false, MAX_HTTP_SIZE);
                let ready = progress.may_be_complete(prefix, head);
                if !matches!(parsed, Ok(None)) {
                    assert!(
                        ready,
                        "withheld {:?} at {end}",
                        String::from_utf8_lossy(response)
                    );
                }
            }
        }
        // A body delimited by the channel closing is never complete before the close.
        let mut progress = ResponseProgress::default();
        assert!(!progress.may_be_complete(b"HTTP/1.1 200 OK\r\n\r\nbody", false));
    }

    /// A relay that still serves the legacy plaintext proxy, for tests exercising it.
    fn test_state(tokens: Vec<String>) -> RelayState {
        let state = RelayState::with_key_store(tokens, None).unwrap();
        state.set_require_e2e(false);
        state
    }

    #[tokio::test]
    async fn a_fresh_relay_refuses_plaintext_with_e2e_required() {
        let state = RelayState::with_key_store(vec![], None).unwrap();
        let refusal = plaintext_gate(&state, &HeaderMap::new(), "fresh-machine", "/api/v1/health")
            .expect_err("a relay refuses plaintext by default");
        assert_eq!(refusal.status(), StatusCode::UPGRADE_REQUIRED);
        let body = to_bytes(refusal.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "E2E_REQUIRED");
        assert_eq!(
            state.inner.plaintext_deprecations.load(Ordering::Relaxed),
            0
        );
    }

    /// The engine status poll is plain HTTP: through the real router it reaches the HTTP
    /// forwarder (here refusing plaintext with its JSON envelope), not the screencast socket's
    /// `browser/{browser_id}` route, which would refuse a non-upgrade GET with bare text.
    #[tokio::test]
    async fn the_engine_status_get_reaches_the_http_forwarder_not_the_screencast() {
        let state = RelayState::with_key_store(vec![], None).unwrap();
        state.inner.require_e2e.store(true, Ordering::Relaxed);
        let (base, server) = spawn_test_relay_with_state(state).await;
        let url = format!(
            "{}/host/fresh-machine/api/v1/browser/engine",
            base.replacen("ws://", "http://", 1)
        );
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let body = client.get(url).send().await.unwrap().text().await.unwrap();
        server.abort();
        let body: serde_json::Value = serde_json::from_str(&body).expect("the forwarder's JSON");
        assert_eq!(body["error"]["code"], "E2E_REQUIRED");
    }
    use super::*;
    use crate::remote::protocol::{DAEMON_WS_BRIDGE_CAPABILITIES, DAEMON_WS_BRIDGE_CAPABILITY};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as TMessage;

    /// Starts an in-process relay server bound to an ephemeral loopback
    /// port and returns its base `ws://` URL along with a handle that
    /// keeps the server task alive for the duration of the test.
    async fn spawn_test_relay() -> (String, tokio::task::JoinHandle<()>) {
        let state = test_state(vec!["test-machine-token".to_string()]);
        spawn_test_relay_with_state(state).await
    }

    async fn spawn_test_relay_with_state(
        state: RelayState,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let router = relay_router(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("relay server exited unexpectedly");
        });

        (format!("ws://{addr}"), handle)
    }

    async fn issue_test_ticket(state: &RelayState, target: &str) -> SocketTicketResponse {
        state.register_device_token("browser-machine", "test-device-token");
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-device-token".parse().unwrap());
        let response = socket_ticket_handler(
            State(state.clone()),
            AxumPath("browser-machine".into()),
            None,
            headers,
            Json(serde_json::json!({"target": target})),
        )
        .await
        .unwrap();
        serde_json::from_slice(
            &to_bytes(response.into_body(), MAX_MESSAGE_SIZE)
                .await
                .unwrap(),
        )
        .unwrap()
    }

    async fn ticket_status(base: &str, machine: &str, token: &str) -> StatusCode {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .post(format!(
                "{}/host/{machine}/api/v1/socket-ticket",
                base.replace("ws://", "http://")
            ))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(r#"{"target":"/api/v1/events"}"#)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn answer_token_authority(
        control: &mut TestSocket,
        base: &str,
        token: &str,
        status: StatusCode,
    ) {
        let notice: IncomingSessionNotice = receive_json(control).await;
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let frame = timeout(Duration::from_secs(5), data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let raw = String::from_utf8(frame.into_data().to_vec()).unwrap();
        assert!(raw.starts_with("GET /api/v1/devices HTTP/1.1\r\n"));
        assert!(raw.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}\r\n",
            token.to_ascii_lowercase()
        )));
        data.send(TMessage::Binary(
            format!(
                "HTTP/1.1 {} {}\r\nContent-Length: 0\r\n\r\n",
                status.as_u16(),
                status.canonical_reason().unwrap()
            )
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();
        // The relay keeps a keep-alive data channel open for reuse, so the test
        // daemon hangs up here instead of waiting for the relay to close it.
        data.close(None).await.unwrap();
    }

    fn ticket_query(
        ticket: &str,
    ) -> Result<Query<SocketQuery>, axum::extract::rejection::QueryRejection> {
        Ok(Query(SocketQuery {
            ticket: Some(ticket.into()),
        }))
    }

    async fn register_security_pin(socket: &mut TestSocket, machine: &str) {
        let registration = security_registration(machine);
        socket
            .send(TMessage::Text(
                serde_json::to_string(&registration).unwrap().into(),
            ))
            .await
            .unwrap();
        let ack: RegisterPairingPinAck = receive_json(socket).await;
        assert_eq!(ack.machine_id, machine);
        assert_eq!(ack.pin, registration.pin);
        assert_eq!(ack.status, "ready");
    }

    fn security_registration(machine: &str) -> RegisterPairingPin {
        RegisterPairingPin {
            generation: None,
            machine_id: machine.into(),
            pin: "123456".into(),
            pairing_token: "security-pairing-secret".into(),
            expires_at: current_time_secs() + 300,
        }
    }

    async fn security_claim(state: &RelayState, pin: &str) -> StatusCode {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/pair/exchange")
            .body(Body::from(
                serde_json::json!({"pin": pin, "deviceName": "security-client"}).to_string(),
            ))
            .unwrap();
        // Supply the accepted peer address, not an untrusted forwarding header.
        let peer = Some(axum::Extension(ConnectInfo(
            "192.0.2.1:12345".parse().unwrap(),
        )));
        match timeout(
            Duration::from_secs(5),
            pair_exchange_handler(State(state.clone()), peer, request),
        )
        .await
        .unwrap()
        {
            Ok(response) => response.status(),
            Err(status) => status,
        }
    }

    async fn assert_socket_rejected(base: &str, path: &str, status: StatusCode) {
        let error = timeout(
            Duration::from_secs(5),
            tokio_tungstenite::connect_async(format!("{base}{path}")),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(error, tokio_tungstenite::tungstenite::Error::Http(response) if response.status() == status)
        );
    }

    #[tokio::test]
    async fn test_security_machine_id_hijack_rejection() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let owner = identity(31, "machine_alpha");
        let (mut original, auth) = authenticate(&base, &owner, false, false).await;
        assert!(auth.success);
        register_security_pin(&mut original, "machine_alpha").await;
        let generation = state.inner.control_channels.lock()["machine_alpha"].generation;
        let (mut attacker, rejection) =
            authenticate(&base, &identity(32, "machine_alpha"), false, false).await;
        assert!(!rejection.success);
        // Authentication happens after HTTP 101, so rejection is a protocol error, not HTTP 401.
        assert!(rejection
            .error
            .unwrap()
            .contains("Machine ID already claimed"));
        assert!(matches!(
            timeout(Duration::from_secs(5), attacker.next())
                .await
                .unwrap(),
            Some(Ok(TMessage::Close(_)))
        ));
        assert_eq!(
            state.inner.machine_public_keys.lock()["machine_alpha"],
            owner.public_key
        );
        assert_eq!(
            state.inner.control_channels.lock()["machine_alpha"].generation,
            generation
        );
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready
        );
        let notice = allocate(&mut original).await;
        assert!(state
            .inner
            .pending_sessions
            .lock()
            .contains_key(&notice.session_id));
        server.abort();
    }

    async fn token_control(base: &str, machine_id: &str) -> TestSocket {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("{base}/tunnel/control")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "authorization",
            "Bearer test-machine-token".parse().unwrap(),
        );
        request
            .headers_mut()
            .insert("x-ferryx-machine-id", machine_id.parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    /// Waits until the relay has processed every frame sent before this point: a Ping's Pong
    /// is written by the same control loop, in order.
    async fn control_barrier(socket: &mut TestSocket) {
        socket
            .send(TMessage::Ping(b"barrier".to_vec().into()))
            .await
            .unwrap();
        loop {
            match timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
            {
                Some(Ok(TMessage::Pong(payload))) if payload.as_ref() == b"barrier" => return,
                Some(Ok(_)) => continue,
                other => panic!("control socket ended before the barrier: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_second_token_daemon_cannot_steal_a_live_alias() {
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut first = token_control(&base, "machine-a").await;
        control_barrier(&mut first).await;
        let first_generation = state.inner.control_channels.lock()["machine-a"].generation;
        // A second daemon sharing the operator token announces the same machine id, then
        // registers a PIN under it.
        let mut second = token_control(&base, "machine-a").await;
        control_barrier(&mut second).await;
        let mut registration = security_registration("machine-a");
        registration.pin = "654321".into();
        second
            .send(TMessage::Text(
                serde_json::to_string(&registration).unwrap().into(),
            ))
            .await
            .unwrap();
        let ack: RegisterPairingPinAck = receive_json(&mut second).await;
        assert_ne!(ack.status, "ready");
        assert_eq!(
            state.inner.control_channels.lock()["machine-a"].generation,
            first_generation,
            "the alias must stay routed to the daemon that holds it"
        );
        assert!(!state.inner.pairings.lock().contains_key("654321"));
        drop(first);
        server.abort();
    }

    #[tokio::test]
    async fn an_ed25519_daemon_cannot_register_a_pin_for_another_machine() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_victim, auth) =
            authenticate(&base, &identity(34, "machine_victim"), false, false).await;
        assert!(auth.success);
        let victim_generation = state.inner.control_channels.lock()["machine_victim"].generation;
        let (mut attacker, auth) =
            authenticate(&base, &identity(35, "machine_attacker"), false, false).await;
        assert!(auth.success);
        attacker
            .send(TMessage::Text(
                serde_json::to_string(&security_registration("machine_victim"))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
        let ack: RegisterPairingPinAck = receive_json(&mut attacker).await;
        assert_eq!(
            ack.status,
            "Machine ID does not match this control identity"
        );
        assert_eq!(
            state.inner.control_channels.lock()["machine_victim"].generation,
            victim_generation
        );
        assert!(state.inner.pairings.lock().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn a_busy_allocation_is_answered_without_dropping_the_control_socket() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut daemon, auth) =
            authenticate(&base, &identity(36, "busy_machine"), false, false).await;
        assert!(auth.success);
        for _ in 0..MAX_PENDING_SESSIONS_PER_MACHINE {
            allocate(&mut daemon).await;
        }
        daemon
            .send(TMessage::Text(r#"{"type":"AllocateSession"}"#.into()))
            .await
            .unwrap();
        let rejected: serde_json::Value = receive_json(&mut daemon).await;
        assert_eq!(rejected["type"], "AllocateSessionRejected");
        assert_eq!(rejected["reason"], "busy");
        // The control socket survives and keeps its registration.
        control_barrier(&mut daemon).await;
        assert!(state
            .inner
            .control_channels
            .lock()
            .contains_key("busy_machine"));
        server.abort();
    }

    fn grant_envelope() -> crate::remote::account_protocol::AccountGrantOfferEnvelope {
        crate::remote::account_protocol::AccountGrantOfferEnvelope {
            machine_id: "grant_machine".into(),
            enrollment_epoch: "1".into(),
            sealed: "c2VhbGVk".into(),
        }
    }

    #[tokio::test]
    async fn concurrent_grant_deliveries_each_get_their_own_ack() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut daemon, auth) =
            authenticate(&base, &identity(37, "grant_machine"), false, false).await;
        assert!(auth.success);
        let first_state = state.clone();
        let first = tokio::spawn(async move {
            first_state
                .deliver_grant_offer("grant_machine", grant_envelope(), None)
                .await
        });
        let delivery: AccountGrantOfferDelivery = receive_json(&mut daemon).await;
        assert_eq!(delivery.machine_id, "grant_machine");
        // A second grant is queued while the first is unacknowledged; it must not be sent
        // yet, so the daemon's first ack cannot be mistaken for it.
        let second_state = state.clone();
        let second = tokio::spawn(async move {
            second_state
                .deliver_grant_offer("grant_machine", grant_envelope(), None)
                .await
        });
        let ack = |id: &str| {
            TMessage::Text(
                serde_json::to_string(&AccountGrantOfferDelivered {
                    grant_id: Some(id.into()),
                    status: "ready".into(),
                })
                .unwrap()
                .into(),
            )
        };
        daemon.send(ack("grant-1")).await.unwrap();
        assert_eq!(
            first.await.unwrap().unwrap().grant_id.as_deref(),
            Some("grant-1")
        );
        let _: AccountGrantOfferDelivery = receive_json(&mut daemon).await;
        daemon.send(ack("grant-2")).await.unwrap();
        assert_eq!(
            second.await.unwrap().unwrap().grant_id.as_deref(),
            Some("grant-2")
        );
        server.abort();
    }

    #[tokio::test]
    async fn an_abandoned_grant_ack_slot_does_not_capture_the_next_delivery() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut daemon, auth) =
            authenticate(&base, &identity(38, "grant_machine"), false, false).await;
        assert!(auth.success);
        let first_state = state.clone();
        let first = tokio::spawn(async move {
            first_state
                .deliver_grant_offer("grant_machine", grant_envelope(), None)
                .await
        });
        let _: AccountGrantOfferDelivery = receive_json(&mut daemon).await;
        // The first caller gives up (as its 10 s timeout would) without any ack.
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let second_state = state.clone();
        let second = tokio::spawn(async move {
            second_state
                .deliver_grant_offer("grant_machine", grant_envelope(), None)
                .await
        });
        // The second delivery is forwarded once the abandoned slot is released.
        let _: AccountGrantOfferDelivery = receive_json(&mut daemon).await;
        daemon
            .send(TMessage::Text(
                serde_json::to_string(&AccountGrantOfferDelivered {
                    grant_id: Some("grant-2".into()),
                    status: "ready".into(),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        assert_eq!(
            second.await.unwrap().unwrap().grant_id.as_deref(),
            Some("grant-2")
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_security_fleet_pin_brute_force_lockout() {
        let state = test_state(vec![]);
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        assert!(state
            .register_pairing(
                "machine_alpha",
                generation,
                security_registration("machine_alpha")
            )
            .is_ok());
        for pin in ["000001", "000002", "000003", "000004", "000005"] {
            assert_eq!(security_claim(&state, pin).await, StatusCode::NOT_FOUND);
        }
        // A locked-out source is told it is rate limited, not that its code was wrong.
        assert_eq!(
            security_claim(&state, "123456").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        let admission = state.inner.pairing_admission.lock();
        let tracker = &admission[&"192.0.2.1".parse::<IpAddr>().unwrap()];
        assert_eq!(tracker.failures, 5);
        assert!(tracker.locked_until.is_some());
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready
        );
        assert!(state.inner.pending_sessions.lock().is_empty());
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn test_security_expired_pin_claim_rejected() {
        let state = test_state(vec![]);
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let mut expired = security_registration("machine_alpha");
        expired.expires_at = current_time_secs() - 10;
        assert!(state
            .register_pairing("machine_alpha", generation, expired)
            .is_err());
        assert_eq!(
            security_claim(&state, "123456").await,
            StatusCode::NOT_FOUND
        );
        assert!(state
            .register_pairing(
                "machine_alpha",
                generation,
                security_registration("machine_alpha")
            )
            .is_ok());
        // Exercise claim-time expiration as well as registration-time rejection, without waiting.
        state
            .inner
            .pairings
            .lock()
            .get_mut("123456")
            .unwrap()
            .registration
            .expires_at = current_time_secs() - 10;
        assert_eq!(
            security_claim(&state, "123456").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready
        );
        assert!(state.inner.pending_sessions.lock().is_empty());
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn test_security_role_swap_prevention() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut daemon, auth) =
            authenticate(&base, &identity(33, "machine_alpha"), false, false).await;
        assert!(auth.success);
        register_security_pin(&mut daemon, "machine_alpha").await;
        for path in [
            "/host/machine_alpha/api/v1/events",
            "/host/machine_alpha/api/v1/terminal/t1",
        ] {
            assert_socket_rejected(&base, path, StatusCode::UNAUTHORIZED).await;
        }
        let (mut client, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let _: ControlChallenge = receive_json(&mut client).await;
        // Trigger explicit rejection, rather than waiting for authentication timeout.
        client
            .send(TMessage::Text(
                r#"{"machineId":"public-client","publicKey":"","timestamp":0}"#.into(),
            ))
            .await
            .unwrap();
        let rejection: ControlAuthResponse = receive_json(&mut client).await;
        assert!(!rejection.success);
        assert!(rejection.error.is_some());
        assert!(matches!(
            timeout(Duration::from_secs(5), client.next())
                .await
                .unwrap(),
            Some(Ok(TMessage::Close(_)))
        ));
        assert_socket_rejected(
            &base,
            "/tunnel/data/unissued-session",
            StatusCode::NOT_FOUND,
        )
        .await;
        assert_eq!(state.inner.control_channels.lock().len(), 1);
        assert!(!state
            .inner
            .machine_public_keys
            .lock()
            .contains_key("public-client"));
        assert!(state.inner.pending_sessions.lock().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn test_security_concurrent_two_daemon_isolation() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let first = identity(34, "daemon_1");
        let second = identity(35, "daemon_2");
        let ((mut daemon_1, a), (mut daemon_2, b)) = tokio::join!(
            authenticate(&base, &first, false, false),
            authenticate(&base, &second, false, false),
        );
        assert!(a.success && b.success);
        register_security_pin(&mut daemon_1, "daemon_1").await;
        allocate(&mut daemon_2).await; // Registration barrier on the second real socket.
                                       // Observe dispatch at the actual mpsc boundary. Retain the original sender so
                                       // daemon_2 remains connected; no elapsed-time absence assertion is needed.
        let (capture, mut unexpected) = mpsc::channel(MAX_PENDING_SESSIONS);
        let original_sender = {
            let mut channels = state.inner.control_channels.lock();
            std::mem::replace(&mut channels.get_mut("daemon_2").unwrap().tx, capture)
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let request = client
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .body(r#"{"pin":"123456","deviceName":"isolated-client"}"#)
            .send();
        let daemon = async {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_1).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let frame = timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let raw = String::from_utf8(frame.into_data().to_vec()).unwrap();
            assert!(raw.starts_with("POST /api/v1/pair/exchange HTTP/1.1\r\n"));
            let body: serde_json::Value =
                serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["code"], "security-pairing-secret");
            assert_eq!(body["deviceName"], "isolated-client");
            data.send(TMessage::Binary(
                b"HTTP/1.1 200 OK\r\nContent-Length: 29\r\n\r\n{\"token\":\"test-device-token\"}"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            data.close(None).await.unwrap();
        };
        let (response, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(request, daemon)
        })
        .await
        .unwrap();
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"token":"test-device-token"}"#
        );
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );
        for target in ["/api/v1/events", "/api/v1/terminal/t1"] {
            let response = client
                .post(format!(
                    "{}/host/daemon_1/api/v1/socket-ticket",
                    base.replace("ws://", "http://")
                ))
                .header("authorization", "Bearer test-device-token")
                .header("content-type", "application/json")
                .body(serde_json::json!({"target": target}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let ticket: SocketTicketResponse =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_socket_rejected(
                &base,
                &format!("/host/daemon_2{target}?ticket={}", ticket.ticket),
                StatusCode::UNAUTHORIZED,
            )
            .await;
        }
        // HTTP completion establishes that all synchronous dispatch decisions finished.
        assert!(matches!(
            unexpected.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        state
            .inner
            .control_channels
            .lock()
            .get_mut("daemon_2")
            .unwrap()
            .tx = original_sender;
        allocate(&mut daemon_2).await; // The unaffected daemon remains usable.
        server.abort();
    }

    #[tokio::test]
    async fn test_socket_ticket_cold_cache_rejects_never_issued_bearer() {
        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state).await;
        let (mut control, auth) =
            authenticate(&base, &identity(40, "authority-machine"), false, false).await;
        assert!(auth.success);
        let request = ticket_status(&base, "authority-machine", "never-issued");
        let authority = answer_token_authority(
            &mut control,
            &base,
            "never-issued",
            StatusCode::UNAUTHORIZED,
        );
        let (status, ()) = tokio::join!(request, authority);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        relay.abort();
    }

    #[tokio::test]
    async fn test_socket_ticket_gateway_confirmed_bearer_is_granted_and_cached() {
        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state.clone()).await;
        let (mut control, auth) =
            authenticate(&base, &identity(41, "authority-machine"), false, false).await;
        assert!(auth.success);
        let request = ticket_status(&base, "authority-machine", "valid-device-one");
        let authority =
            answer_token_authority(&mut control, &base, "valid-device-one", StatusCode::OK);
        let (status, ()) = tokio::join!(request, authority);
        assert_eq!(status, StatusCode::OK);
        assert!(state.has_fresh_device_token("authority-machine", "valid-device-one"));
        assert_eq!(
            ticket_status(&base, "authority-machine", "valid-device-one").await,
            StatusCode::OK
        );
        relay.abort();
    }

    #[tokio::test]
    async fn test_socket_ticket_expired_cache_rechecks_gateway_and_rejects_revoked_bearer() {
        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state.clone()).await;
        let (mut control, auth) =
            authenticate(&base, &identity(42, "authority-machine"), false, false).await;
        assert!(auth.success);
        state.register_device_token("authority-machine", "revoked-device");
        state
            .paired_tokens
            .lock()
            .get_mut(&("authority-machine".into(), "revoked-device".into()))
            .unwrap()
            .validated_at = Instant::now() - DEVICE_TOKEN_CACHE_TTL;
        let request = ticket_status(&base, "authority-machine", "revoked-device");
        let authority = answer_token_authority(
            &mut control,
            &base,
            "revoked-device",
            StatusCode::UNAUTHORIZED,
        );
        let (status, ()) = tokio::join!(request, authority);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!state.has_fresh_device_token("authority-machine", "revoked-device"));
        relay.abort();
    }

    #[tokio::test]
    async fn a_refused_device_token_is_not_probed_again_and_cached_refusals_do_not_lock_out() {
        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state.clone()).await;
        let (mut control, auth) =
            authenticate(&base, &identity(44, "authority-machine"), false, false).await;
        assert!(auth.success);
        let request = ticket_status(&base, "authority-machine", "refused-device");
        let authority = answer_token_authority(
            &mut control,
            &base,
            "refused-device",
            StatusCode::UNAUTHORIZED,
        );
        let (status, ()) = tokio::join!(request, authority);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // The same bearer is refused from the negative cache. A probe would open a session the
        // test never answers, so the request would time out instead of returning 401.
        for _ in 0..3 {
            assert_eq!(
                ticket_status(&base, "authority-machine", "refused-device").await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(state.inner.pending_sessions.lock().is_empty());
        // Only the refusal the machine itself answered counts, and it counts toward the
        // device-token lockout, never toward control/attach admission for the same address.
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(state.inner.device_token_admission.lock()[&ip].failures, 1);
        assert_eq!(state.inner.admission.lock()[&ip].failures, 0);
        for _ in 0..5 {
            assert_eq!(
                ticket_status(&base, "authority-machine", "refused-device").await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(!state.device_token_locked_out(ip));
        assert!(state.admit(ip, Instant::now()));
        relay.abort();
    }

    #[tokio::test]
    async fn machine_refused_device_tokens_lock_device_routes_but_not_control_admission() {
        let state = test_state(vec![]);
        let ip: IpAddr = "192.0.2.30".parse().unwrap();
        for _ in 0..5 {
            state.record_device_token_refusal(ip);
        }
        assert!(state.device_token_locked_out(ip));
        // The daemon behind the same address still reconnects its control channel.
        assert!(state.admit(ip, Instant::now()));
        assert!(state.inner.admission.lock()[&ip].locked_until.is_none());
    }

    #[tokio::test]
    async fn test_socket_ticket_cache_keeps_two_valid_tokens_for_one_machine() {
        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state.clone()).await;
        let (mut control, auth) =
            authenticate(&base, &identity(43, "authority-machine"), false, false).await;
        assert!(auth.success);
        for token in ["valid-device-one", "valid-device-two"] {
            let request = ticket_status(&base, "authority-machine", token);
            let authority = answer_token_authority(&mut control, &base, token, StatusCode::OK);
            let (status, ()) = tokio::join!(request, authority);
            assert_eq!(status, StatusCode::OK);
        }
        for token in ["valid-device-one", "valid-device-two"] {
            assert_eq!(
                ticket_status(&base, "authority-machine", token).await,
                StatusCode::OK
            );
            assert!(state.has_fresh_device_token("authority-machine", token));
        }
        relay.abort();
    }

    #[test]
    fn a_malformed_socket_query_is_a_bad_request_not_an_auth_failure() {
        assert_eq!(
            socket_query_rejection(Some("ticket=t&cols=080")),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            socket_query_rejection(Some("ticket=t&rows=70000")),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            socket_query_rejection(Some("ticket=t&unknown=1")),
            StatusCode::BAD_REQUEST
        );
        // A missing ticket or a credential-carrying key stays an authorization failure.
        assert_eq!(socket_query_rejection(None), StatusCode::UNAUTHORIZED);
        assert_eq!(
            socket_query_rejection(Some("cols=80")),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            socket_query_rejection(Some("ticket=t&access_token=permanent")),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            socket_query_rejection(Some("token=permanent")),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_terminal_socket_with_a_noncanonical_dimension_answers_400() {
        let (base, server) = spawn_test_relay().await;
        assert_socket_rejected(
            &base,
            "/host/browser-machine/api/v1/terminal/t1?ticket=t&cols=080",
            StatusCode::BAD_REQUEST,
        )
        .await;
        server.abort();
    }

    #[test]
    fn every_device_route_trims_the_bearer_the_same_way() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer  padded-token ".parse().unwrap());
        assert_eq!(device_bearer(&headers), Some("padded-token"));
        headers.insert("authorization", "Bearer    ".parse().unwrap());
        assert_eq!(device_bearer(&headers), None);
        headers.insert("authorization", "Basic abc".parse().unwrap());
        assert_eq!(device_bearer(&headers), None);
    }

    #[tokio::test]
    async fn a_socket_ticket_accepts_a_bearer_with_surrounding_whitespace() {
        let state = test_state(vec![]);
        let (_generation, _notices, _grants) =
            state.register_control_channel("browser-machine".into());
        state.register_device_token("browser-machine", "padded-token");
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer padded-token ".parse().unwrap());
        let response = socket_ticket_handler(
            State(state.clone()),
            AxumPath("browser-machine".into()),
            None,
            headers,
            Json(serde_json::json!({"target": "/api/v1/events"})),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_relay_socket_ticket_issuance_and_single_use() {
        let state = test_state(vec![]);
        let (_generation, _control, _grants) =
            state.register_control_channel("browser-machine".into());
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        assert_eq!(
            uuid::Uuid::parse_str(&ticket.ticket)
                .unwrap()
                .get_version_num(),
            4
        );
        assert!(ticket.expires_at > current_time_secs());
        assert!(ticket.expires_at <= current_time_secs() + 30);
        assert_eq!(
            consume_socket_ticket(
                &state,
                ticket_query(&ticket.ticket),
                None,
                "browser-machine",
                "/api/v1/events"
            ),
            Ok("test-device-token".into())
        );
        assert_eq!(
            consume_socket_ticket(
                &state,
                ticket_query(&ticket.ticket),
                None,
                "browser-machine",
                "/api/v1/events"
            ),
            Err(StatusCode::UNAUTHORIZED)
        );
        for (machine, target) in [
            ("other", "/api/v1/events"),
            ("browser-machine", "/api/v1/terminal/t1"),
        ] {
            let ticket = issue_test_ticket(&state, "/api/v1/events").await;
            assert_eq!(
                consume_socket_ticket(&state, ticket_query(&ticket.ticket), None, machine, target),
                Err(StatusCode::UNAUTHORIZED)
            );
            assert!(!state
                .inner
                .pending_socket_tickets
                .lock()
                .contains_key(&ticket.ticket));
        }
    }

    #[tokio::test]
    async fn test_relay_socket_ticket_expired_rejected() {
        let state = test_state(vec![]);
        let (_generation, _control, _grants) =
            state.register_control_channel("browser-machine".into());
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        state
            .inner
            .pending_socket_tickets
            .lock()
            .get_mut(&ticket.ticket)
            .unwrap()
            .3 = current_time_secs() - 1;
        assert_eq!(
            consume_socket_ticket(
                &state,
                ticket_query(&ticket.ticket),
                None,
                "browser-machine",
                "/api/v1/events"
            ),
            Err(StatusCode::UNAUTHORIZED)
        );
    }

    #[tokio::test]
    async fn a11_expired_ticket_wire_boundary() {
        let state = test_state(vec![]);
        let (_generation, _control, _grants) =
            state.register_control_channel("browser-machine".into());
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        // Inject time's exact boundary, never wait for wall-clock expiry.
        state
            .inner
            .pending_socket_tickets
            .lock()
            .get_mut(&ticket.ticket)
            .unwrap()
            .3 = current_time_secs();
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            assert_socket_rejected(
                &base,
                &format!(
                    "/host/browser-machine/api/v1/events?ticket={}",
                    ticket.ticket
                ),
                StatusCode::UNAUTHORIZED,
            )
            .await;
            assert!(!state
                .inner
                .pending_socket_tickets
                .lock()
                .contains_key(&ticket.ticket));
            println!("A11 expired ticket exact boundary: actual WS401; single-use record consumed");
        }))
        .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// `claim_pairing` validates against a control generation and then releases the
    /// lock; dispatch happens afterwards and picks the then-current channel. If the
    /// owner reconnects inside that window, the replacement must not be handed a claim
    /// it never authorized, so dispatch re-checks the generation the claim carried.
    #[tokio::test]
    async fn test_relay_dispatch_rejects_a_replaced_control_channel() {
        let state = test_state(vec![]);
        let machine = "dispatch-window";
        let (tx, mut rx) = mpsc::channel(4);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 5,
                tx,
                capabilities: Arc::default(),
            },
        );

        // A claim carrying a superseded generation must be refused outright.
        assert_eq!(
            state.open_session_channel_at(machine, Some(4)).await.err(),
            Some(StatusCode::GONE),
            "dispatch must refuse a generation the current control channel never held"
        );

        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(state.inner.pending_sessions.lock().is_empty());
        // Observe the exact dispatch boundary, then cancel the pending request.
        let mut dispatch = Box::pin(state.open_session_channel_at(machine, Some(5)));
        let notice = tokio::select! {
            result = &mut dispatch => panic!("dispatch returned before its data half: {:?}", result.err()),
            notice = timeout(Duration::from_secs(5), rx.recv()) => notice.unwrap().unwrap(),
        };
        assert!(state
            .inner
            .pending_sessions
            .lock()
            .contains_key(&notice.session_id));
        // Dropping the owning future (not a Pin reference) runs SessionGuard.
        drop(dispatch);
        assert!(state.inner.pending_sessions.lock().is_empty());
    }

    #[test]
    fn test_relay_pairing_claim_uses_relay_generation_not_client_attempt_counter() {
        // relay_client.rs starts each coordinator's pairing-attempt counter at 0 and
        // bumps it per attempt, so every machine's FIRST pairing sends attempt 1. The
        // relay allocates control generations from a relay-wide counter that session
        // allocation also advances. Comparing those two numbers made an ordinary second
        // machine's first pairing fail, so the claim must use the relay-stamped value.
        let state = test_state(vec![]);

        // A first machine occupies the relay, advancing the relay-wide counter.
        let (first_tx, _first_rx) = mpsc::channel(1);
        let first_generation = 1;
        state.inner.control_channels.lock().insert(
            "machine-one".to_owned(),
            ControlChannel {
                generation: first_generation,
                tx: first_tx,
                capabilities: Arc::default(),
            },
        );

        // A second machine connects later, so its control generation is NOT 1.
        let second_generation = 9;
        let (second_tx, _second_rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            "machine-two".to_owned(),
            ControlChannel {
                generation: second_generation,
                tx: second_tx,
                capabilities: Arc::default(),
            },
        );

        // Its very first pairing attempt is client attempt 1.
        state
            .register_pairing(
                "machine-two",
                second_generation,
                RegisterPairingPin {
                    generation: Some(1),
                    machine_id: "machine-two".into(),
                    pin: "778899".into(),
                    pairing_token: "machine-two-first-pairing".into(),
                    expires_at: current_time_secs() + 120,
                },
            )
            .unwrap();

        let request = PublicPairExchangeRequest {
            pin: Some("778899".into()),
            code: None,
            pairing_token: None,
            device_name: "second-device".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let claim = state
            .claim_pairing("127.0.0.1".parse().unwrap(), &request, None)
            .expect("an ordinary first pairing from a second machine must succeed");
        assert_eq!(claim.machine_id, "machine-two");

        // An omitted client attempt number must not become a bypass either: the claim
        // is gated on the relay's own generation, so replacing the owner still revokes.
        state
            .register_pairing(
                "machine-one",
                first_generation,
                RegisterPairingPin {
                    generation: None,
                    machine_id: "machine-one".into(),
                    pin: "112233".into(),
                    pairing_token: "machine-one-null-generation".into(),
                    expires_at: current_time_secs() + 120,
                },
            )
            .unwrap();
        let (replacement_tx, _replacement_rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            "machine-one".to_owned(),
            ControlChannel {
                generation: first_generation + 100,
                tx: replacement_tx,
                capabilities: Arc::default(),
            },
        );
        let stale_request = PublicPairExchangeRequest {
            pin: Some("112233".into()),
            code: None,
            pairing_token: None,
            device_name: "stale-device".into(),
            installation_id: None,
            attach_public_key: None,
        };
        assert_eq!(
            state
                .claim_pairing("127.0.0.4".parse().unwrap(), &stale_request, None)
                .err(),
            Some(StatusCode::NOT_FOUND),
            "an omitted client generation must not bypass the relay generation check"
        );
    }

    #[test]
    fn test_relay_pairing_claim_requires_the_live_control_identity() {
        // The exchange hands back credentials attributed to the registering machine.
        // That attribution is only sound while the registering machine is still the
        // live control identity for the generation it registered under.
        let state = test_state(vec![]);
        let machine = "exchange-machine";
        let (tx, _rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 3,
                tx,
                capabilities: Arc::default(),
            },
        );

        let registration = RegisterPairingPin {
            generation: Some(3),
            machine_id: machine.into(),
            pin: "525354".into(),
            pairing_token: "exchange-pairing-token".into(),
            expires_at: current_time_secs() + 120,
        };
        state.register_pairing(machine, 3, registration).unwrap();

        let request = PublicPairExchangeRequest {
            pin: Some("525354".into()),
            code: None,
            pairing_token: None,
            device_name: "test-device".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // The registering control channel is replaced before the code is exchanged.
        let (new_tx, _new_rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 4,
                tx: new_tx,
                capabilities: Arc::default(),
            },
        );
        assert_eq!(
            state.claim_pairing(ip, &request, None).err(),
            Some(StatusCode::NOT_FOUND),
            "a pairing registered by a superseded control identity must not be claimable"
        );

        // And with no control channel at all, the identity cannot be vouched for.
        state.inner.control_channels.lock().remove(machine);
        assert_eq!(
            state
                .claim_pairing("127.0.0.2".parse().unwrap(), &request, None)
                .err(),
            Some(StatusCode::NOT_FOUND),
            "a pairing for a departed control identity must not be claimable"
        );

        // Restoring the exact registering generation makes it claimable again, so the
        // guard is about identity liveness rather than blanket refusal.
        let (restored_tx, _restored_rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 3,
                tx: restored_tx,
                capabilities: Arc::default(),
            },
        );
        let claim = state
            .claim_pairing("127.0.0.3".parse().unwrap(), &request, None)
            .expect("live control identity must be able to complete the exchange");
        assert_eq!(claim.machine_id, machine);
    }

    #[test]
    fn session_kind_selects_the_splice_lifetime() {
        assert_eq!(SessionKind::Http.lifetime(), Duration::from_secs(3600));
        assert!(SessionKind::RemoteDesktop.lifetime() > Duration::from_secs(3600));
        assert_eq!(SessionKind::default(), SessionKind::Http);

        let state = test_state(vec![]);
        let machine = "kind-machine";
        let (tx, _rx) = mpsc::channel(4);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 1,
                tx,
                capabilities: Arc::default(),
            },
        );
        assert!(state.issue_session_of_kind(
            machine,
            "rd",
            Some(1),
            true,
            SessionKind::RemoteDesktop
        ));
        assert!(state.issue_session(machine, "http", Some(1), true));
        // A plain session is parsed by the relay and can never be given the long lifetime.
        assert!(state.issue_session_of_kind(
            machine,
            "plain",
            Some(1),
            false,
            SessionKind::RemoteDesktop
        ));
        assert_eq!(
            state.session_lifetime("rd"),
            SessionKind::RemoteDesktop.lifetime()
        );
        assert_eq!(state.session_lifetime("http"), SessionKind::Http.lifetime());
        assert_eq!(
            state.session_lifetime("plain"),
            SessionKind::Http.lifetime()
        );
        assert_eq!(
            state.session_lifetime("unknown"),
            SessionKind::Http.lifetime()
        );
    }

    #[test]
    fn attach_session_kind_is_optional_on_the_wire() {
        // An older client sends no kind and an older relay echoes none: both read as Http.
        let old: AttachSessionRequest =
            serde_json::from_str(r#"{"machineId":"m"}"#).expect("old request");
        assert_eq!(old.session_kind, SessionKind::Http);
        let rd: AttachSessionRequest =
            serde_json::from_str(r#"{"machineId":"m","sessionKind":"remoteDesktop"}"#)
                .expect("rd request");
        assert_eq!(rd.session_kind, SessionKind::RemoteDesktop);
        let old_reply: AttachSessionResponse =
            serde_json::from_str(r#"{"sessionId":"s","machineId":"m","opaque":true}"#)
                .expect("old reply");
        assert_eq!(old_reply.session_kind, SessionKind::Http);
    }

    #[test]
    fn test_relay_stream_half_is_bound_to_the_allocating_control_generation() {
        // A session is authorized by one control channel. If the owner reconnects
        // (new generation), a half offered against the old authorization must be
        // refused rather than proxied into the new session.
        let state = test_state(vec![]);
        let machine = "generation-machine";
        let (tx, _rx) = mpsc::channel(4);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 7,
                tx,
                capabilities: Arc::default(),
            },
        );

        assert!(state.issue_session(machine, "session-gen-7", Some(7), false));
        // Same generation still attaches.
        assert!(state.reserve_half("session-gen-7", HalfKind::Data).is_ok());

        assert!(state.issue_session(machine, "session-stale", Some(7), false));
        // The daemon reconnects: same machine, new control generation.
        let (new_tx, _new_rx) = mpsc::channel(4);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 8,
                tx: new_tx,
                capabilities: Arc::default(),
            },
        );
        assert_eq!(
            state.reserve_half("session-stale", HalfKind::Data).err(),
            Some(StatusCode::GONE),
            "a half from a superseded control generation must not attach"
        );

        // The owner disconnecting entirely also invalidates its pending sessions.
        assert!(state.issue_session(machine, "session-orphan", Some(8), false));
        state.inner.control_channels.lock().remove(machine);
        assert_eq!(
            state.reserve_half("session-orphan", HalfKind::Data).err(),
            Some(StatusCode::GONE),
            "a half for a departed owner must not attach"
        );
    }

    #[test]
    fn test_relay_key_store_merges_concurrent_enrollments_and_rejects_corrupt_records() {
        // Two relay processes share one ownership file. Each loaded the store before the
        // other enrolled, so a blind write of an in-memory snapshot would drop the peer's
        // record. Enrollments must merge instead.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine_keys.json");

        let first = RelayState::new_with_key_store(vec![], &path).unwrap();
        let second = RelayState::new_with_key_store(vec![], &path).unwrap();

        let alpha = identity(41, "alpha-machine");
        let beta = identity(42, "beta-machine");
        let auth = |id: &crate::remote::auth::MachineIdentity, machine: &str| ControlAuth {
            machine_id: machine.to_owned(),
            public_key: id.public_key.clone(),
            display_name: machine.to_owned(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };

        first
            .bind_machine_key(&auth(&alpha, "alpha-machine"))
            .unwrap();
        second
            .bind_machine_key(&auth(&beta, "beta-machine"))
            .unwrap();

        let persisted: HashMap<String, String> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            persisted.contains_key("alpha-machine"),
            "a second relay must not drop the first relay's enrollment"
        );
        assert!(persisted.contains_key("beta-machine"));

        // A record that cannot authenticate anything is an unusable authorization
        // decision, so loading it must fail loudly rather than silently.
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, br#"{"ghost-machine":"not-a-real-key"}"#).unwrap();
        assert!(
            RelayState::new_with_key_store(vec![], &corrupt).is_err(),
            "an invalid persisted public key must be rejected on load"
        );
    }

    #[test]
    fn test_relay_register_pairing_is_idempotent_for_identical_retries() {
        // A lost ACK makes the daemon re-send the SAME registration. That retry must
        // report success instead of "already registered", must not duplicate the entry,
        // and must not let another machine claim the same code.
        let state = test_state(vec![]);
        let machine = "retry-machine";
        let (tx, _rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 1,
                tx,
                capabilities: Arc::default(),
            },
        );

        let registration = RegisterPairingPin {
            generation: Some(1),
            machine_id: machine.into(),
            pin: "246813".into(),
            pairing_token: "retry-pairing-secret".into(),
            expires_at: current_time_secs() + 120,
        };

        assert!(state
            .register_pairing(machine, 1, registration.clone())
            .is_ok());
        // The identical retry is satisfied, not rejected.
        assert!(
            state
                .register_pairing(machine, 1, registration.clone())
                .is_ok(),
            "an identical re-registration must be idempotent"
        );
        // Exactly one entry exists for that PIN.
        assert_eq!(
            state
                .inner
                .pairings
                .lock()
                .values()
                .filter(|p| p.registration.pin == "246813")
                .count(),
            1
        );

        // A DIFFERENT machine presenting the same PIN is still refused.
        let (other_tx, _other_rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            "other-machine".to_owned(),
            ControlChannel {
                generation: 1,
                tx: other_tx,
                capabilities: Arc::default(),
            },
        );
        let mut hijack = registration.clone();
        hijack.machine_id = "other-machine".into();
        hijack.pairing_token = "other-pairing-secret".into();
        assert!(
            state.register_pairing("other-machine", 1, hijack).is_err(),
            "a different machine must not claim an active pairing code"
        );
    }

    #[test]
    fn test_relay_register_pairing_caps_lease_lifetime() {
        // A 6-digit numeric code is only safe as a short lease, so a client-supplied
        // far-future expiry must be refused rather than trusted.
        let state = test_state(vec![]);
        let machine = "lease-machine";
        // Hold the receiver so the channel stays open for the duration of the test.
        let (tx, _rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 1,
                tx,
                capabilities: Arc::default(),
            },
        );

        let registration = |expires_at: u64| RegisterPairingPin {
            generation: Some(1),
            machine_id: machine.into(),
            pin: "654321".into(),
            pairing_token: "lease-pairing-secret".into(),
            expires_at,
        };

        // A day-long lease is rejected outright.
        assert!(state
            .register_pairing(machine, 1, registration(current_time_secs() + 86_400))
            .is_err());
        // Exceeding the cap by more than the clock-skew allowance is still rejected.
        assert!(state
            .register_pairing(
                machine,
                1,
                registration(
                    current_time_secs() + MAX_PAIRING_LEASE + PAIRING_CLOCK_SKEW_TOLERANCE + 1
                )
            )
            .is_err());
        // A lease inside the cap is accepted, so the guard is not simply refusing everything.
        assert!(state
            .register_pairing(
                machine,
                1,
                registration(current_time_secs() + MAX_PAIRING_LEASE - 5)
            )
            .is_ok());
    }

    #[test]
    fn a_full_lease_from_a_daemon_whose_clock_runs_ahead_is_accepted_and_capped() {
        // A daemon asks for the full lease on its own clock. When that clock is a couple
        // of seconds ahead of the relay, the expiry lands just past the relay's cap; the
        // relay must still register the code, holding it to the cap on its own clock.
        let state = test_state(vec![]);
        let machine = "skewed-machine";
        let (tx, _rx) = mpsc::channel(1);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 1,
                tx,
                capabilities: Arc::default(),
            },
        );
        let daemon_clock_lead = 2;
        let registration = RegisterPairingPin {
            generation: Some(1),
            machine_id: machine.into(),
            pin: "246810".into(),
            pairing_token: "skewed-pairing-token".into(),
            expires_at: current_time_secs() + daemon_clock_lead + MAX_PAIRING_LEASE,
        };
        state
            .register_pairing(machine, 1, registration)
            .expect("a full lease from a slightly fast daemon clock must register");
        let stored = state.inner.pairings.lock()["246810"]
            .registration
            .expires_at;
        assert!(stored <= current_time_secs() + MAX_PAIRING_LEASE);
    }

    #[tokio::test]
    async fn the_relay_carries_an_account_attach_only_as_ciphertext() {
        use crate::remote::attach_crypto::WebSocketByteStream;
        use crate::remote::session_transport::{establish_session, SessionTransport};
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, _notices, _grants) = state.register_control_channel("opaque-load".into());
        let session = "opaque-e2e";
        assert!(state.issue_session("opaque-load", session, Some(generation), true));
        let recorded = state.tap_session_traffic(session);

        let machine = {
            let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
            crate::remote::attach_identity::AttachIdentity {
                public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
                private_key: STANDARD.encode(secret.to_bytes()),
            }
        };
        let client_dir = tempfile::tempdir().unwrap();
        let device_public = crate::remote::attach_client::load_or_generate_client_attach_identity(
            client_dir.path(),
        )
        .expect("client identity")
        .public_key;

        // The daemon half: the same responder `relay_client::handle_session` runs, reached
        // through the relay's data route.
        let daemon = tokio::spawn({
            let base = base.clone();
            let machine = machine.clone();
            async move {
                let (ws, _) =
                    tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{session}"))
                        .await
                        .unwrap();
                let expected = STANDARD.decode(&device_public).expect("device key");
                let transport = establish_session(
                    WebSocketByteStream::new(ws),
                    true,
                    Some(&machine),
                    "opaque-load",
                    session,
                    "3",
                    move |key: &[u8; 32]| key.as_slice() == expected.as_slice(),
                )
                .await
                .expect("attached session");
                let SessionTransport::Attached { mut secure, .. } = transport else {
                    panic!("expected an attached transport");
                };
                let received = secure.recv_frame().await.expect("decrypted frame");
                secure
                    .send_frame(b"FERRYX_E2EE_REPLY terminal output")
                    .await
                    .expect("daemon reply");
                received
            }
        });

        // The account client half: encrypts before anything leaves the process.
        let mut secure = crate::paired_host::attach::attach_relay_session(
            &base,
            session,
            "opaque-load",
            &machine.public_key,
            "3",
            client_dir.path(),
        )
        .await
        .expect("account attach handshake");
        let sentinel = b"FERRYX_E2EE_SENTINEL typing keystrokes".to_vec();
        secure.send_frame(&sentinel).await.expect("send");

        let decrypted = timeout(Duration::from_secs(10), daemon)
            .await
            .expect("daemon replied in time")
            .expect("daemon task");
        assert_eq!(decrypted, sentinel, "only the daemon could read this");

        let reply = timeout(Duration::from_secs(10), secure.recv_frame())
            .await
            .expect("client received reply in time")
            .expect("client reply");
        assert_eq!(reply, b"FERRYX_E2EE_REPLY terminal output");

        let spliced = String::from_utf8_lossy(&recorded.lock()).to_string();
        assert!(
            !spliced.contains("FERRYX_E2EE_SENTINEL"),
            "the spliced copy must never contain terminal plaintext"
        );
        assert!(
            !spliced.contains("keystrokes") && !spliced.contains("terminal output"),
            "no fragment of the payload may survive in the spliced copy"
        );
        assert!(
            !recorded.lock().is_empty(),
            "the relay must have forwarded spliced frames"
        );
        server.abort();
    }

    fn e2e_attach_identity() -> crate::remote::attach_identity::AttachIdentity {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        crate::remote::attach_identity::AttachIdentity {
            public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
            private_key: STANDARD.encode(secret.to_bytes()),
        }
    }

    /// Allocates one `?e2e=1` attach session with `bearer` and returns the parsed answer.
    async fn allocate_e2e(http: &str, bearer: &str, machine: &str) -> AttachSessionResponse {
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .post(format!("{http}/api/v1/attach/session?e2e=1"))
            .bearer_auth(bearer)
            .header("X-Ferryx-Client-Build", "web-test-e2e")
            .json(&serde_json::json!({ "machineId": machine }))
            .send()
            .await
            .expect("allocation request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[RELAY_E2E_HEADER], "1");
        let allocated: AttachSessionResponse = response.json().await.expect("allocation body");
        assert!(allocated.opaque, "an e2e allocation must be opaque");
        assert_eq!(allocated.machine_id, machine);
        allocated
    }

    /// The daemon half of an e2e session: the responder `relay_client::handle_session` runs,
    /// reached through the relay's data route, carrying decrypted bytes to `gateway`.
    fn spawn_e2e_daemon(
        base: String,
        session: String,
        machine_id: &'static str,
        machine: crate::remote::attach_identity::AttachIdentity,
        device_public: String,
        gateway: tokio::io::DuplexStream,
    ) -> tokio::task::JoinHandle<()> {
        use crate::remote::attach_crypto::WebSocketByteStream;
        use crate::remote::session_transport::{
            establish_session, proxy_secure_to_gateway, SessionTransport,
        };
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        tokio::spawn(async move {
            let (ws, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{session}"))
                .await
                .expect("daemon data half");
            let expected = STANDARD.decode(&device_public).expect("device key");
            let transport = establish_session(
                WebSocketByteStream::new(ws),
                true,
                Some(&machine),
                machine_id,
                &session,
                "7",
                move |key: &[u8; 32]| key.as_slice() == expected.as_slice(),
            )
            .await
            .expect("attached session");
            let SessionTransport::Attached { secure, .. } = transport else {
                panic!("expected an attached transport");
            };
            let _ = proxy_secure_to_gateway(secure, gateway).await;
        })
    }

    fn http_response_complete(raw: &[u8]) -> bool {
        let text = String::from_utf8_lossy(raw);
        let Some(split) = text.find("\r\n\r\n") else {
            return false;
        };
        let length = text[..split]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        raw.len() >= split + 4 + length
    }

    #[tokio::test]
    async fn an_e2e_host_proxy_request_never_reaches_the_relay_in_plaintext() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const MACHINE: &str = "e2e-machine";
        const TOKEN: &str = "e2e-device-token";

        // No account state: a self-hosted relay must still allocate with a device token.
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let http = base.replace("ws://", "http://");
        let (_generation, mut notices, _grants) = state.register_control_channel(MACHINE.into());
        state.register_device_token(MACHINE, TOKEN);

        let machine = e2e_attach_identity();
        let client_dir = tempfile::tempdir().unwrap();
        let device_public = crate::remote::attach_client::load_or_generate_client_attach_identity(
            client_dir.path(),
        )
        .expect("client identity")
        .public_key;

        // HTTP over one encrypted session.
        let allocated = allocate_e2e(&http, TOKEN, MACHINE).await;
        let notice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .expect("control notice in time")
            .expect("control notice");
        assert_eq!(notice.session_id, allocated.session_id);
        assert!(notice.opaque, "the daemon must be told to attach securely");
        let http_tap = state.tap_session_traffic(&allocated.session_id);

        let (mut gateway_peer, gateway_local) = tokio::io::duplex(64 * 1024);
        let daemon = spawn_e2e_daemon(
            base.clone(),
            allocated.session_id.clone(),
            MACHINE,
            machine.clone(),
            device_public.clone(),
            gateway_local,
        );
        let gateway = tokio::spawn(async move {
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = gateway_peer.read(&mut buffer).await.expect("gateway read");
                assert!(read > 0, "gateway closed before the request head");
                request.extend_from_slice(&buffer[..read]);
            }
            let text = String::from_utf8(request).expect("plaintext request at the gateway");
            let marker = text
                .split_once("workspaceId=")
                .and_then(|(_, rest)| rest.split(' ').next())
                .expect("marker in the request line")
                .to_string();
            let body = format!(r#"{{"workspaceId":"{marker}"}}"#);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            gateway_peer
                .write_all(response.as_bytes())
                .await
                .expect("gateway write");
            (text, gateway_peer)
        });

        let mut secure = crate::paired_host::attach::attach_relay_session(
            &base,
            &allocated.session_id,
            MACHINE,
            &machine.public_key,
            "7",
            client_dir.path(),
        )
        .await
        .expect("client attach handshake");
        secure
            .send_frame(
                format!(
                    "GET /api/v1/sessions?workspaceId=MARKER_E2E_HTTP_7f3a HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 0\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("send request");
        let mut response = Vec::new();
        while !http_response_complete(&response) {
            let frame = timeout(Duration::from_secs(10), secure.recv_frame())
                .await
                .expect("response frame in time")
                .expect("response frame");
            response.extend_from_slice(&frame);
        }
        let response = String::from_utf8(response).expect("utf-8 response");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("MARKER_E2E_HTTP_7f3a"));
        let (seen, _gateway_peer) = timeout(Duration::from_secs(5), gateway)
            .await
            .expect("gateway in time")
            .expect("gateway task");
        assert!(
            seen.starts_with("GET /api/v1/sessions?workspaceId=MARKER_E2E_HTTP_7f3a HTTP/1.1\r\n")
        );

        // A WebSocket-style stream gets its own fresh encrypted session.
        let socket_allocated = allocate_e2e(&http, TOKEN, MACHINE).await;
        assert_ne!(socket_allocated.session_id, allocated.session_id);
        let socket_notice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .expect("socket notice in time")
            .expect("socket notice");
        assert_eq!(socket_notice.session_id, socket_allocated.session_id);
        assert!(socket_notice.opaque);
        let socket_tap = state.tap_session_traffic(&socket_allocated.session_id);

        let (mut echo_peer, echo_local) = tokio::io::duplex(64 * 1024);
        let socket_daemon = spawn_e2e_daemon(
            base.clone(),
            socket_allocated.session_id.clone(),
            MACHINE,
            machine.clone(),
            device_public,
            echo_local,
        );
        let echo = tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            loop {
                let read = echo_peer.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    return;
                }
                if echo_peer.write_all(&buffer[..read]).await.is_err() {
                    return;
                }
            }
        });
        let mut socket = crate::paired_host::attach::attach_relay_session(
            &base,
            &socket_allocated.session_id,
            MACHINE,
            &machine.public_key,
            "7",
            client_dir.path(),
        )
        .await
        .expect("socket attach handshake");
        let payload = b"terminal input: echo MARKER_E2E\n".to_vec();
        socket.send_frame(&payload).await.expect("send payload");
        let mut echoed = Vec::new();
        while echoed.len() < payload.len() {
            let frame = timeout(Duration::from_secs(10), socket.recv_frame())
                .await
                .expect("echo frame in time")
                .expect("echo frame");
            echoed.extend_from_slice(&frame);
        }
        assert_eq!(echoed, payload);

        for (name, tap) in [("http", &http_tap), ("socket", &socket_tap)] {
            let spliced = tap.lock().clone();
            assert!(
                !spliced.is_empty(),
                "the relay must have spliced the {name} session"
            );
            let spliced = String::from_utf8_lossy(&spliced);
            assert!(
                !spliced.contains("MARKER_E2E"),
                "the {name} session must never cross the relay in plaintext"
            );
            assert!(
                !spliced.contains(TOKEN),
                "the bearer inside the {name} session must never cross the relay in plaintext"
            );
        }
        echo.abort();
        daemon.abort();
        socket_daemon.abort();
        server.abort();
    }

    #[tokio::test]
    async fn a_legacy_client_without_e2e_still_works_and_logs_deprecation() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) = state.register_control_channel("m".into());
        let device_token = "legacy-device-token";
        state.register_device_token("m", device_token);
        let (base, server) = spawn_test_relay_with_account_state(state.clone(), None).await;
        let http_base = base.replace("ws://", "http://");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/m/api/v1/health");
            async move {
                client
                    .get(url)
                    .bearer_auth(device_token)
                    .header("X-Ferryx-Client-Build", "web-0.9.0-legacy")
                    .send()
                    .await
            }
        });
        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(served, 1);
        let response = settled
            .expect("request task must not panic")
            .expect("plaintext proxy request must still answer");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            state.inner.plaintext_deprecations.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            state.inner.last_plaintext_build.lock().as_deref(),
            Some("web-0.9.0-legacy")
        );

        let ticket = client
            .post(format!("{http_base}/host/m/api/v1/socket-ticket"))
            .bearer_auth(device_token)
            .header("X-Ferryx-Client-Build", "web-0.9.0-legacy")
            .json(&serde_json::json!({ "target": "/api/v1/events" }))
            .send()
            .await
            .expect("socket-ticket request");
        assert_eq!(ticket.status(), StatusCode::OK);
        let issued: SocketTicketResponse = ticket.json().await.expect("ticket body");
        assert!(!issued.ticket.is_empty());
        assert_eq!(
            state.inner.plaintext_deprecations.load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            state.inner.last_plaintext_build.lock().as_deref(),
            Some("web-0.9.0-legacy")
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_relay_requiring_e2e_refuses_plaintext_with_a_typed_error() {
        let state = test_state(vec![]);
        state.set_require_e2e(true);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("strict-machine".into());
        let device_token = "strict-device-token";
        state.register_device_token("strict-machine", device_token);
        let (base, server) = spawn_test_relay_with_account_state(state.clone(), None).await;
        let http_base = base.replace("ws://", "http://");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        let plain = timeout(
            Duration::from_secs(5),
            client
                .get(format!("{http_base}/host/strict-machine/api/v1/health"))
                .bearer_auth(device_token)
                .send(),
        )
        .await
        .expect("a refusal must not wait on the machine")
        .expect("plaintext request");
        assert_eq!(plain.status(), StatusCode::UPGRADE_REQUIRED);
        let body: serde_json::Value = plain.json().await.unwrap();
        assert_eq!(body["error"]["code"], "E2E_REQUIRED");
        assert_eq!(body["error"]["retryable"], false);

        let ticket = timeout(
            Duration::from_secs(5),
            client
                .post(format!(
                    "{http_base}/host/strict-machine/api/v1/socket-ticket"
                ))
                .bearer_auth(device_token)
                .json(&serde_json::json!({ "target": "/api/v1/events" }))
                .send(),
        )
        .await
        .expect("a refusal must not wait on the machine")
        .expect("socket-ticket request");
        assert_eq!(ticket.status(), StatusCode::UPGRADE_REQUIRED);
        let body: serde_json::Value = ticket.json().await.unwrap();
        assert_eq!(body["error"]["code"], "E2E_REQUIRED");

        // A WebSocket route answers the same 426 instead of upgrading.
        assert_socket_rejected(
            &base,
            "/host/strict-machine/api/v1/events?ticket=never-issued",
            StatusCode::UPGRADE_REQUIRED,
        )
        .await;
        assert!(
            notices.try_recv().is_err(),
            "a refused plaintext request must never open a data channel"
        );
        assert_eq!(
            state.inner.plaintext_deprecations.load(Ordering::Relaxed),
            0
        );

        // Only `e2e=1` is admissible on the allocation route.
        let bad = client
            .post(format!("{http_base}/api/v1/attach/session?e2e=0"))
            .bearer_auth(device_token)
            .json(&serde_json::json!({ "machineId": "strict-machine" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let unknown = client
            .post(format!("{http_base}/api/v1/attach/session?e2e=1&x=1"))
            .bearer_auth(device_token)
            .json(&serde_json::json!({ "machineId": "strict-machine" }))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
        assert_eq!(unknown.headers()[RELAY_E2E_HEADER], "1");
        // The account-only allocation (no e2e query) is not marked.
        let plain = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(device_token)
            .json(&serde_json::json!({ "machineId": "strict-machine" }))
            .send()
            .await
            .unwrap();
        assert!(plain.headers().get(RELAY_E2E_HEADER).is_none());
        let stranger = client
            .post(format!("{http_base}/api/v1/attach/session?e2e=1"))
            .bearer_auth("not-a-device-token")
            .json(&serde_json::json!({ "machineId": "strict-machine" }))
            .send();
        // An uncached token is probed on the machine; answer the probe 401.
        let (stranger, ()) = tokio::join!(stranger, async {
            let (line, mut data) = next_machine_request(&base, &mut notices).await;
            assert_eq!(line, DEVICE_PROBE_REQUEST_LINE);
            reply_http(&mut data, StatusCode::UNAUTHORIZED, b"").await;
        });
        let stranger = stranger.unwrap();
        assert_eq!(stranger.status(), StatusCode::UNAUTHORIZED);
        // A current relay marks even its refusal, so the client knows the token was revoked.
        assert_eq!(stranger.headers()[RELAY_E2E_HEADER], "1");
        assert!(stranger.headers()["access-control-expose-headers"]
            .to_str()
            .unwrap()
            .contains(RELAY_E2E_HEADER));
        let body: serde_json::Value = stranger.json().await.unwrap();
        assert_eq!(body["code"], "UNAUTHORIZED");

        // The encrypted allocation still succeeds.
        let allocated = allocate_e2e(&http_base, device_token, "strict-machine").await;
        let notice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .expect("control notice in time")
            .expect("control notice");
        assert_eq!(notice.session_id, allocated.session_id);
        assert!(notice.opaque);
        server.abort();
    }

    #[tokio::test]
    async fn an_opaque_session_splices_frames_the_relay_never_parses() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, _notices, _grants) = state.register_control_channel("opaque-load".into());
        let session = "opaque-session-1";
        assert!(state.issue_session("opaque-load", session, Some(generation), true));

        let (mut daemon, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{session}"))
                .await
                .unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/opaque/{session}"))
                .await
                .unwrap();

        // The client's bytes reach the daemon verbatim: the relay splices and never parses.
        let sentinel = b"FERRYX_E2EE_SENTINEL".to_vec();
        client
            .send(TMessage::Binary(sentinel.clone().into()))
            .await
            .unwrap();
        let seen = timeout(Duration::from_secs(5), daemon.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(seen.into_data().as_ref(), sentinel.as_slice());

        // The daemon's reply travels back the same way.
        let reply = b"FERRYX_E2EE_REPLY".to_vec();
        daemon
            .send(TMessage::Binary(reply.clone().into()))
            .await
            .unwrap();
        let back = timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(back.into_data().as_ref(), reply.as_slice());

        // A plain session is never served over the opaque route, and an opaque session is
        // never served over the plain client route.
        let plain = "plain-session-1";
        assert!(state.issue_session("opaque-load", plain, Some(generation), false));
        assert!(
            tokio_tungstenite::connect_async(format!("{base}/tunnel/opaque/{plain}"))
                .await
                .is_err()
        );
        assert!(
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/{session}"))
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_sealed_grant_reaches_the_daemon_control_socket() {
        let state = test_state(vec![]);
        let probe = state.clone();
        let (base, server) = spawn_test_relay_with_state(state).await;
        let owner = identity(1, "grant-machine");
        let (mut socket, response) =
            authenticate_with_token(&base, &owner, false, false, None).await;
        assert!(response.success);

        let envelope = crate::remote::account_protocol::AccountGrantOfferEnvelope {
            machine_id: owner.machine_id.clone(),
            enrollment_epoch: "7".into(),
            sealed: "c2VhbGVkLWdyYW50".into(),
        };
        let machine = owner.machine_id.clone();
        let deliver = tokio::spawn(async move {
            probe
                .deliver_grant_offer(&machine, envelope, Some("c2ln".into()))
                .await
        });

        // The daemon receives the sealed blob exactly as the account sealed it.
        let delivered: AccountGrantOfferDelivery = receive_json(&mut socket).await;
        assert_eq!(delivered.machine_id, owner.machine_id);
        assert_eq!(delivered.envelope.sealed, "c2VhbGVkLWdyYW50");
        assert_eq!(
            delivered.account_signature.as_deref(),
            Some("c2ln"),
            "the account signature travels along"
        );
        socket
            .send(TMessage::Text(
                serde_json::to_string(&AccountGrantOfferDelivered {
                    grant_id: Some("grant-1".into()),
                    status: "ready".into(),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();

        let ack = deliver.await.unwrap().unwrap();
        assert_eq!(ack.status, "ready");
        assert_eq!(ack.grant_id.as_deref(), Some("grant-1"));

        // A machine with no live control socket cannot be handed a grant.
        let orphan = test_state(vec![]);
        assert!(orphan
            .deliver_grant_offer(
                "no-such-machine",
                crate::remote::account_protocol::AccountGrantOfferEnvelope {
                    machine_id: "no-such-machine".into(),
                    enrollment_epoch: "7".into(),
                    sealed: "c2VhbGVk".into(),
                },
                None,
            )
            .await
            .is_err());
        server.abort();
    }

    #[tokio::test]
    async fn a_grant_for_the_announced_machine_id_reaches_a_token_keyed_control_socket() {
        // A daemon with FERRYX_MACHINE_TOKEN registers under its bearer token and announces its
        // account machine id (x-ferryx-machine-id); the account service delivers by that id.
        let state = test_state(vec![]);
        let (generation, _notices, mut grants) =
            state.register_control_channel("operator-token".into());
        state.bind_control_alias("operator-token", "enrolled-machine".into());

        let probe = state.clone();
        let deliver = tokio::spawn(async move {
            probe
                .deliver_grant_offer(
                    "enrolled-machine",
                    crate::remote::account_protocol::AccountGrantOfferEnvelope {
                        machine_id: "enrolled-machine".into(),
                        enrollment_epoch: "1".into(),
                        sealed: "c2VhbGVk".into(),
                    },
                    None,
                )
                .await
        });
        let request = grants
            .recv()
            .await
            .expect("grant reaches the token-keyed socket");
        assert_eq!(request.delivery.machine_id, "enrolled-machine");
        request
            .ack
            .send(AccountGrantOfferDelivered {
                grant_id: Some("grant-1".into()),
                status: "ready".into(),
            })
            .unwrap();
        assert_eq!(deliver.await.unwrap().unwrap().status, "ready");

        // Closing the socket retires the alias with it: no stale grant route survives.
        state.unregister_control_channel("operator-token", generation);
        assert!(!state
            .inner
            .grant_channels
            .lock()
            .contains_key("enrolled-machine"));
        assert!(!state
            .inner
            .control_channels
            .lock()
            .contains_key("enrolled-machine"));
    }

    #[tokio::test]
    async fn an_opaque_allocation_tells_the_daemon_to_attach_securely() {
        let state = test_state(vec![]);
        let machine = "opaque-machine";
        let (tx, mut rx) = mpsc::channel(4);
        state.inner.control_channels.lock().insert(
            machine.to_owned(),
            ControlChannel {
                generation: 1,
                tx,
                capabilities: Arc::default(),
            },
        );

        assert!(state.issue_session(machine, "session-opaque", Some(1), true));
        let notice = rx.try_recv().expect("opaque notice");
        assert_eq!(notice.session_id, "session-opaque");
        assert!(notice.opaque, "the daemon must be told to attach securely");

        assert!(state.issue_session(machine, "session-plain", Some(1), false));
        assert!(!rx.try_recv().expect("plain notice").opaque);
    }

    #[tokio::test]
    async fn test_relay_browser_ws_terminal_bridge_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Retain the state handle so the test can seed the device-token cache: the
        // bridge under test is the WebSocket upgrade, not ticket authorization.
        let state = test_state(vec!["test-machine-token".to_string()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut control, auth) =
            authenticate(&base, &identity(12, "browser-machine"), false, false).await;
        assert!(auth.success);
        // An acknowledged control operation is the registration barrier.
        allocate(&mut control).await;
        state.register_device_token("browser-machine", "test-device-token");
        let response = reqwest::Client::new()
            .post(format!(
                "{}/host/browser-machine/api/v1/socket-ticket",
                base.replace("ws://", "http://")
            ))
            .header("authorization", "Bearer test-device-token")
            .timeout(Duration::from_secs(5))
            .header("content-type", "application/json")
            .body(r#"{"target":"/api/v1/terminal/t1"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let ticket: SocketTicketResponse =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        for query in [
            String::new(),
            "?token=permanent".into(),
            format!("?ticket={}&access_token=permanent", ticket.ticket),
        ] {
            let error = tokio_tungstenite::connect_async(format!(
                "{base}/host/browser-machine/api/v1/terminal/t1{query}"
            ))
            .await
            .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == StatusCode::UNAUTHORIZED)
            );
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let gateway = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                crate::remote::InspectHandshake(
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                        assert_eq!(request.uri().path(), "/api/v1/terminal/t1");
                        assert_eq!(
                            request.uri().query(),
                            Some("daemonEpoch=9007199254740993&afterSequence=18446744073709551615")
                        );
                        assert_eq!(
                            request.headers()["authorization"],
                            "Bearer test-device-token"
                        );
                    },
                ),
            )
            .await
            .unwrap();
            for expected in [
                TMessage::Text("input".into()),
                TMessage::Binary(vec![0, 1, 255].into()),
                TMessage::Ping(vec![7].into()),
            ] {
                assert_eq!(ws.next().await.unwrap().unwrap(), expected);
                ws.send(match expected {
                    TMessage::Ping(bytes) => TMessage::Pong(bytes),
                    other => other,
                })
                .await
                .unwrap();
            }
            // Consume any forwarded pong before the close frame.
            loop {
                match ws.next().await.unwrap().unwrap() {
                    TMessage::Close(_) => {
                        ws.flush().await.unwrap();
                        break;
                    }
                    TMessage::Pong(_) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        };
        let daemon = async {
            let notice: IncomingSessionNotice = receive_json(&mut control).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
            let (mut read, mut write) = tcp.into_split();
            let mut buffer = [0; 8192];
            loop {
                tokio::select! {
                    frame = data.next() => match frame {
                        Some(Ok(TMessage::Binary(bytes))) => write.write_all(&bytes).await.unwrap(),
                        Some(Ok(TMessage::Close(_))) => { data.flush().await.unwrap(); break; },
                        None => break,
                        Some(Ok(_)) => {},
                        Some(Err(error)) => panic!("data channel failed: {error}"),
                    },
                    count = read.read(&mut buffer) => {
                        let count = count.unwrap();
                        if count == 0 { data.close(None).await.unwrap(); break; }
                        data.send(TMessage::Binary(buffer[..count].to_vec().into())).await.unwrap();
                    }
                }
            }
        };
        let browser = async {
            let url = format!(
                "{base}/host/browser-machine/api/v1/terminal/t1?ticket={}&daemonEpoch=9007199254740993&afterSequence=18446744073709551615",
                ticket.ticket
            );
            let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let error = tokio_tungstenite::connect_async(&url).await.unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == StatusCode::UNAUTHORIZED)
            );
            for frame in [
                TMessage::Text("input".into()),
                TMessage::Binary(vec![0, 1, 255].into()),
                TMessage::Ping(vec![7].into()),
            ] {
                ws.send(frame.clone()).await.unwrap();
                let expected = match frame {
                    TMessage::Ping(bytes) => TMessage::Pong(bytes),
                    other => other,
                };
                assert_eq!(ws.next().await.unwrap().unwrap(), expected);
            }
            ws.close(None).await.unwrap();
            let mut observed_close = false;
            while let Some(frame) = ws.next().await {
                if matches!(frame.unwrap(), TMessage::Close(_)) {
                    observed_close = true;
                    break;
                }
            }
            assert!(observed_close, "browser EOF is not a close acknowledgement");
            eprintln!("Q4 browser close acknowledgement observed=true");
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(browser, daemon, gateway);
        })
        .await
        .unwrap();
        server.abort();
    }

    #[test]
    fn coordinator_pairs_through_relay_to_real_gateway() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(real_gateway_fixture())
        }));
        drop(runtime); // Joins all Axum upgrade/connection and reverse-channel tasks.
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    async fn real_gateway_fixture() {
        use crate::remote::{relay_client::RelayClient, state::RemoteGatewayState};
        let (base, relay) = spawn_test_relay().await;
        let terminal = Arc::new(crate::terminal::TerminalService::new(
            Arc::new(crate::terminal::PtyManager::new()),
            Arc::new(crate::terminal::TerminalOutputHub::default()),
        ));
        // Retain handles so the test can spawn a PTY on the SAME service and registry the
        // gateway serves, which is what makes the later attachment genuinely end-to-end.
        let terminal_handle = Arc::clone(&terminal);
        let registry = crate::worktree::WorkspaceRegistry::new();
        let registry_handle = registry.clone();
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            terminal, registry, None, None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = listener.local_addr().unwrap();
        let router = crate::remote::server::create_remote_router(state.clone());
        let gateway = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = RelayClient::with_identity(
            &base,
            identity(19, "real-gateway"),
            gateway_addr.to_string(),
        )
        .with_enrollment_token("test-machine-token")
        .with_auth_manager((*state.auth_manager).clone());
        let coordinator = client.pairing_coordinator();
        let control = tokio::spawn(async move { client.run().await });
        let workspace = tempfile::tempdir().unwrap();
        let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let session = coordinator
                .generate_pairing(Duration::from_secs(60))
                .await
                .unwrap();
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let url = format!("{}/api/v1/pair/exchange", base.replace("ws://", "http://"));
            let response = http
                .post(&url)
                .header("content-type", "application/json")
                .body(
                    serde_json::json!({
                        "code": session.pairing_token, "deviceName": "real browser"
                    })
                    .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert!(body["machineId"].as_str().is_some_and(|id| !id.is_empty()));
            assert!(body["displayName"]
                .as_str()
                .is_some_and(|name| !name.is_empty()));
            let device = state
                .auth_manager
                .validate_token(body["token"].as_str().unwrap())
                .unwrap();
            assert_eq!(device.name, "real browser");
            // Given a completed exchange, only its issued device token may get tickets.
            for (token, expected) in [
                ("unissued-device-token", StatusCode::UNAUTHORIZED),
                (body["token"].as_str().unwrap(), StatusCode::OK),
            ] {
                // When requesting a socket ticket through the public HTTP surface.
                let ticket = http
                    .post(format!(
                        "{}/host/real-gateway/api/v1/socket-ticket",
                        base.replace("ws://", "http://")
                    ))
                    .bearer_auth(token)
                    .header("content-type", "application/json")
                    .body(r#"{"target":"/api/v1/events"}"#)
                    .send()
                    .await
                    .unwrap();
                // Then issuance reflects the authenticated device identity.
                assert_eq!(ticket.status(), expected);
            }
            assert!(state
                .auth_manager
                .exchange_pairing_code(&session.pairing_token, "replay")
                .is_err());

            // The auditor's F10 requirement: issuance alone is not end-to-end. Carry the
            // paired device credential through an actual authenticated terminal attachment
            // over the relay and prove real bytes flow from the real gateway's PTY.
            let device_token = body["token"].as_str().unwrap().to_owned();
            // Spawn a real PTY on the real gateway's terminal service, in a real worktree.

            registry_handle
                .register("e2e-workspace", workspace.path())
                .expect("register workspace");
            let manager = registry_handle.manager("e2e-workspace").expect("manager");
            let mut command = portable_pty::CommandBuilder::new(if cfg!(windows) {
                "cmd.exe"
            } else {
                "/bin/sh"
            });
            command.cwd(workspace.path());
            #[cfg(windows)]
            command.args(["/D", "/Q"]);

            let (session_id, _pty_rx) = terminal_handle
                .spawn_in_worktree(command, 80, 24, &manager, workspace.path())
                .expect("real gateway PTY session");

            let ticket = http
                .post(format!(
                    "{}/host/real-gateway/api/v1/socket-ticket",
                    base.replace("ws://", "http://")
                ))
                .bearer_auth(&device_token)
                .header("content-type", "application/json")
                .body(format!(r#"{{"target":"/api/v1/terminal/{session_id}"}}"#))
                .send()
                .await
                .unwrap();
            assert_eq!(ticket.status(), StatusCode::OK);
            let ticket: SocketTicketResponse =
                serde_json::from_slice(&ticket.bytes().await.unwrap()).unwrap();

            // Declare desktop selection as a different session to test that unselected sessions are rejected.
            state.set_active_selection(crate::remote::RemoteActiveDesktopSelection {
                workspace_id: None,
                worktree_slug: None,
                worktree_label: None,
                session_id: Some("different-session".into()),
                ..Default::default()
            });

            // The gateway attaches only the active desktop session. A valid ticket for a
            // non-selected session therefore carries no terminal data: the relay completes the
            // upgrade before it learns the upstream verdict, so the stream is torn down instead
            // of serving output. Assert no payload is delivered rather than asserting on the
            // handshake result, which is a relay-proxy implementation detail.
            {
                use futures_util::StreamExt;
                if let Ok((mut refused, _)) = tokio_tungstenite::connect_async(format!(
                    "{base}/host/real-gateway/api/v1/terminal/{session_id}?ticket={}",
                    ticket.ticket
                ))
                .await
                {
                    let delivered = timeout(Duration::from_secs(5), refused.next())
                        .await
                        .unwrap();
                    assert!(
                        matches!(
                            delivered,
                            None | Some(Err(_)) | Some(Ok(TMessage::Close(_)))
                        ),
                        "non-selected terminal must close, not merely remain silent: {delivered:?}"
                    );
                }
            }

            // Declare the desktop selection exactly as the real desktop does.
            state.set_active_selection(crate::remote::RemoteActiveDesktopSelection {
                workspace_id: None,
                worktree_slug: None,
                worktree_label: None,
                session_id: Some(session_id.clone()),
                ..Default::default()
            });

            // The first ticket was consumed by the refused attempt, so mint a fresh one.
            let ticket = http
                .post(format!(
                    "{}/host/real-gateway/api/v1/socket-ticket",
                    base.replace("ws://", "http://")
                ))
                .bearer_auth(&device_token)
                .header("content-type", "application/json")
                .body(format!(r#"{{"target":"/api/v1/terminal/{session_id}"}}"#))
                .send()
                .await
                .unwrap();
            assert_eq!(ticket.status(), StatusCode::OK);
            let ticket: SocketTicketResponse =
                serde_json::from_slice(&ticket.bytes().await.unwrap()).unwrap();

            // A single-use ticket authorizes the upgrade; the permanent token never
            // appears in the WebSocket URL.
            let (mut terminal_socket, _) = tokio_tungstenite::connect_async(format!(
                "{base}/host/real-gateway/api/v1/terminal/{session_id}?ticket={}",
                ticket.ticket
            ))
            .await
            .expect("authenticated terminal attachment over relay");

            // Drive the real PTY and await its echo instead of sleeping: the shell must
            // return the marker we wrote through the relay-proxied socket.
            use futures_util::{SinkExt, StreamExt};
            #[cfg(not(windows))]
            terminal_socket
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    b"printf 'ferryx_%s_marker\\n' executed\n".to_vec().into(),
                ))
                .await
                .unwrap();

            // Startup and live cursor queries must both arrive through the real socket.
            #[cfg(windows)]
            let mut answered_queries = 0usize;

            let echoed = timeout(Duration::from_secs(20), async {
                let mut seen = String::new();
                while let Some(Ok(message)) = terminal_socket.next().await {
                    match message {
                        tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                            seen.push_str(&String::from_utf8_lossy(&bytes));

                            #[cfg(windows)]
                            {
                                // Counted cumulatively and never erased: the daemon already answers
                                // ConPTY's ESC[6n], so once the query appears we only send the test
                                // command (without writing a duplicate CPR into the shell).
                                let queries = seen.matches("\x1b[6n").count();
                                while answered_queries < queries {
                                    terminal_socket
                                        .send(TMessage::Binary(
                                            b"set Q4_WORD=executed\recho ferryx_%Q4_WORD%_marker\r"
                                                .to_vec()
                                                .into(),
                                        ))
                                        .await
                                        .unwrap();
                                    answered_queries += 1;
                                }
                            }
                        }
                        tokio_tungstenite::tungstenite::Message::Text(text) => {
                            seen.push_str(&text);
                        }
                        _ => {}
                    }
                    if seen.contains("ferryx_executed_marker") {
                        return true;
                    }
                }
                false
            })
            .await
            .expect("terminal output arrived before the deadline");
            assert!(
                echoed,
                "real PTY output must traverse the relay to the paired browser"
            );

            // A single-use ticket must not authorize a second attachment.
            assert!(tokio_tungstenite::connect_async(format!(
                "{base}/host/real-gateway/api/v1/terminal/{session_id}?ticket={}",
                ticket.ticket
            ))
            .await
            .is_err());

            terminal_socket.close(None).await.unwrap();
        }))
        .await;
        for id in terminal_handle.list_sessions() {
            terminal_handle
                .close_session(&id)
                .await
                .expect("close owned real PTY");
        }
        assert!(terminal_handle.list_sessions().is_empty());
        control.abort();
        gateway.abort();
        relay.abort();
        assert!(control.await.unwrap_err().is_cancelled());
        assert!(gateway.await.unwrap_err().is_cancelled());
        assert!(relay.await.unwrap_err().is_cancelled());
        workspace.close().unwrap();
        println!("R4 PTY cleanup: owned sessions explicitly closed; listeners/reverse joined; private workspace removed");
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn test_relay_pair_exchange_success() {
        let (base, server) = spawn_test_relay().await;
        let (mut control, auth) =
            authenticate(&base, &identity(9, "pair-machine"), false, false).await;
        assert!(auth.success);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for (pin, token, route, credential) in [
            (
                "123456",
                "pairing-secret-one",
                "/api/v1/pair/exchange",
                serde_json::json!({"pin":"123456"}),
            ),
            (
                "234567",
                "pairing-secret-two",
                "/host/pair-machine/api/v1/pair/exchange",
                serde_json::json!({"pairingToken":"pairing-secret-two"}),
            ),
            (
                "345678",
                "pairing-secret-three",
                "/api/v1/pair/exchange",
                serde_json::json!({"code":"345678"}),
            ),
            (
                "456789",
                "pairing-secret-four",
                "/api/v1/pair/exchange",
                serde_json::json!({"code":"pairing-secret-four"}),
            ),
        ] {
            let registration = RegisterPairingPin {
                generation: None,
                pin: pin.into(),
                pairing_token: token.into(),
                machine_id: "pair-machine".into(),
                expires_at: current_time_secs() + 60,
            };
            control
                .send(TMessage::Text(
                    serde_json::to_string(&registration).unwrap().into(),
                ))
                .await
                .unwrap();
            let ack: RegisterPairingPinAck = receive_json(&mut control).await;
            assert_eq!(ack.status, "ready");
            let mut payload = credential;
            payload["deviceName"] = "test-device".into();
            payload["installationId"] = "test-inst-uuid-1234".into();
            payload["attachPublicKey"] = "test-attach-key".into();
            let url = format!("{}{route}", base.replace("ws://", "http://"));
            let request = client
                .post(&url)
                .header("content-type", "application/json")
                .body(payload.to_string())
                .send();
            let daemon = async {
                let notice: IncomingSessionNotice = receive_json(&mut control).await;
                let (mut data, _) = tokio_tungstenite::connect_async(format!(
                    "{base}/tunnel/data/{}",
                    notice.session_id
                ))
                .await
                .unwrap();
                let frame = timeout(Duration::from_secs(5), data.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let raw = String::from_utf8(frame.into_data().to_vec()).unwrap();
                assert!(raw.starts_with("POST /api/v1/pair/exchange HTTP/1.1\r\n"));
                let body: serde_json::Value =
                    serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["code"], token);
                assert_eq!(body["deviceName"], "test-device");
                assert_eq!(body["installationId"], "test-inst-uuid-1234");
                // The client's attach key reaches the machine, which decides whether to bind it.
                assert_eq!(body["attachPublicKey"], "test-attach-key");
                let body = br#"{"token":"device-token"}"#;
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Daemon: yes\r\nContent-Length: {}\r\n\r\n", body.len());
                data.send(TMessage::Binary(response.into_bytes().into()))
                    .await
                    .unwrap();
                data.send(TMessage::Binary(body.to_vec().into()))
                    .await
                    .unwrap();
                // The relay keeps the keep-alive channel for reuse; hang up cleanly.
                data.close(None).await.unwrap();
            };
            let (response, ()) = tokio::join!(request, daemon);
            let response = response.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-daemon"], "yes");
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["token"], "device-token");
            let replay = client
                .post(url)
                .body(payload.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(replay.status(), StatusCode::NOT_FOUND);
        }
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_pair_exchange_unknown_pin_returns_404() {
        let (base, server) = spawn_test_relay().await;
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .timeout(Duration::from_secs(5))
            .body(r#"{"pin":"000000","deviceName":"test"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_pair_exchange_lockout_after_failures() {
        let (base, server) = spawn_test_relay().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for attempt in 0..6 {
            let response = client
                .post(format!(
                    "{}/api/v1/pair/exchange",
                    base.replace("ws://", "http://")
                ))
                .header("x-forwarded-for", format!("192.0.2.{attempt}"))
                .body(r#"{"pin":"000000","deviceName":"test"}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if attempt < 5 {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }
            );
            if attempt == 5 {
                let retry_after: u64 = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse().ok())
                    .expect("a lockout names when to retry");
                assert!((1..=ADMISSION_WINDOW.as_secs()).contains(&retry_after));
                let body: serde_json::Value = response.json().await.unwrap();
                assert_eq!(body["code"], "pairing_rate_limited");
            }
        }
        server.abort();
    }

    #[test]
    fn rejects_registration_when_capability_format_is_invalid() {
        // Given an authenticated machine and malformed capabilities.
        for token in [
            "short",
            "abcdefghijklmnop_",
            "abcdefghijklmnop/",
            "éabcdefghijklmnop",
            &"a".repeat(65),
        ] {
            let state = test_state(vec![]);
            let (generation, _notices, _grants) = state.register_control_channel("machine".into());
            let mut registration = security_registration("machine");
            registration.pairing_token = token.into();
            // When registering the pairing capability.
            let result = state.register_pairing("machine", generation, registration);
            // Then the registration is rejected.
            assert!(result.is_err(), "accepted {token}");
        }
    }

    #[tokio::test]
    async fn routes_session_when_path_is_colon_scoped() {
        // Given a valid scoped session path and an offline machine.
        let state = test_state(vec![]);
        let path = "session/workspace:session-1";
        let request = Request::builder()
            .uri(format!("/host/machine/api/v1/{path}"))
            .body(Body::empty())
            .unwrap();
        // When proxying the session request.
        let result = host_http_handler(
            State(state),
            AxumPath(("machine".into(), path.into())),
            None,
            request,
        )
        .await;
        // Then routing succeeds and the offline machine is reported, not forbidden.
        assert_eq!(result.unwrap().status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_reference_chat_read_admits_every_field_the_host_declares() {
        // The host's own `ReferenceChatReadQuery` declares these; every reference-chat read
        // route deserializes it, so the relay must not refuse a query the host accepts.
        let query = "hostId=local&ownerId=owner&epoch=1&backendSessionId=s&providerSessionId=p\
                     &registryId=codex&limit=50&cursor=3&cursorStream=codex-transcript:abc";
        for suffix in ["history", "screen", "prompt", "files/attachment-1"] {
            let path = format!("reference-chat/session-1/{suffix}");
            assert!(
                validate_http_query(&path, Some(query)).is_ok(),
                "{path} must admit every field the host's read query declares"
            );
            assert!(
                validate_http_query(&path, Some("repoPath=/etc/passwd")).is_err(),
                "{path} must still refuse a field the contract does not define"
            );
        }
    }

    #[test]
    fn the_payload_allowlist_admits_only_the_fields_the_handler_reads() {
        let path = "reference-chat/session-1/payload";
        let identity = "hostId=local&ownerId=owner&epoch=1&backendSessionId=s&providerSessionId=p&registryId=codex&ref=payload-ref";
        assert!(
            validate_http_query(path, Some(identity)).is_ok(),
            "the payload handler reads the target fence and ref"
        );
        for extra in [
            "limit=50",
            "cursor=3",
            "cursorStream=codex-transcript:abc",
            "after=%7B%7D",
        ] {
            let query = format!("{identity}&{extra}");
            assert!(
                validate_http_query(path, Some(&query)).is_err(),
                "{extra} is not read by the payload handler"
            );
        }
    }

    /// Widening the allowlist changes the response SHAPE, never the admission decisions.
    #[test]
    fn the_reference_chat_allowlist_still_refuses_what_it_always_refused() {
        let path = "reference-chat/session-1/screen";
        // A field the contract does not define.
        assert_eq!(
            validate_http_query(path, Some("repoPath=/etc/passwd")),
            Err(StatusCode::BAD_REQUEST)
        );
        // A field with no `=`.
        assert_eq!(
            validate_http_query(path, Some("ownerId=owner&epoch")),
            Err(StatusCode::BAD_REQUEST)
        );
        // A bad `%` escape.
        assert_eq!(
            validate_http_query(path, Some("ownerId=%GG")),
            Err(StatusCode::BAD_REQUEST)
        );
        // The same field twice.
        assert_eq!(
            validate_http_query(path, Some("ownerId=a&ownerId=b")),
            Err(StatusCode::BAD_REQUEST)
        );
        // An oversized query.
        let oversized = format!("ownerId={}", "a".repeat(17 * 1024));
        assert_eq!(
            validate_http_query(path, Some(&oversized)),
            Err(StatusCode::BAD_REQUEST)
        );
        // A control character in a value.
        assert_eq!(
            validate_http_query(path, Some("ownerId=%00")),
            Err(StatusCode::BAD_REQUEST)
        );
        // The frozen route table still denies everything outside it.
        assert!(!allowed_http_route(
            &Method::GET,
            "reference-chat/session-1"
        ));
        assert!(!allowed_http_route(
            &Method::GET,
            "reference-chat/session-1/secret"
        ));
    }

    #[tokio::test]
    async fn a_refused_query_answers_with_the_machine_envelope() {
        // A bare `StatusCode` error becomes a bodyless 400, which is what a caller on this
        // surface must never see.
        let state = test_state(vec![]);
        let path = "reference-chat/session-1/screen";
        let request = Request::builder()
            .uri(format!("/host/machine/api/v1/{path}?repoPath=/etc/passwd"))
            .body(Body::empty())
            .unwrap();
        let response = host_http_handler(
            State(state),
            AxumPath(("machine".into(), path.into())),
            None,
            request,
        )
        .await
        .expect("a refused query is a response, not a bare status");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).expect("the refusal carries a JSON envelope");
        assert_eq!(parsed["error"]["code"].as_str(), Some("INVALID_REQUEST"));
        assert_eq!(parsed["error"]["retryable"].as_bool(), Some(false));
        assert!(parsed["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()));
    }

    /// F-5: the machine envelope is the reference-chat batch's contract only. Every other
    /// route keeps the parent's bodyless 400, which is the shape the machine's own handlers
    /// still answer for the same malformed query.
    #[tokio::test]
    async fn a_refused_query_outside_reference_chat_stays_a_bodyless_400() {
        let state = test_state(vec![]);
        let path = "fs/directories";
        let request = Request::builder()
            .uri(format!("/host/machine/api/v1/{path}?repoPath=/etc/passwd"))
            .body(Body::empty())
            .unwrap();
        let result = host_http_handler(
            State(state),
            AxumPath(("machine".into(), path.into())),
            None,
            request,
        )
        .await;
        let Err(status) = result else {
            panic!("a non-reference-chat refusal must not carry the machine envelope");
        };
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn accepts_target_when_session_is_colon_scoped() {
        // Given a workspace-scoped terminal session.
        let target = "/api/v1/terminal/workspace:session-1";
        // When checking the socket target.
        let valid = valid_socket_target(target);
        // Then the target is accepted.
        assert!(valid);
    }

    #[test]
    fn test_phase4_relay_valid_socket_target_allows_browser() {
        assert!(valid_socket_target("/api/v1/browser/b1"));
        assert!(valid_socket_target("/api/v1/browser/b-test_123.valid"));
        assert!(!valid_socket_target("/api/v1/browser/"));
        assert!(!valid_socket_target("/api/v1/browser/has/slash"));
    }

    #[test]
    fn protects_origin_when_gateway_sends_sensitive_headers() {
        // Given a gateway response that attempts to mutate shared-origin state.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nCache-Control: public\r\nPragma: cache\r\nClear-Site-Data: *\r\nSet-Cookie: sid=secret\r\nService-Worker-Allowed: /\r\n\r\n";
        // When filtering the gateway response.
        let response = parse_http_response(raw, false, false).unwrap().unwrap();
        // Then caching and origin-mutating headers are blocked.
        assert_eq!(response.headers()["cache-control"], "no-store, private");
        assert_eq!(response.headers()["pragma"], "no-cache");
        for name in ["clear-site-data", "set-cookie", "service-worker-allowed"] {
            assert!(!response.headers().contains_key(name));
        }
    }

    #[tokio::test]
    async fn test_http_response_framing() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: x-hop\r\nX-Hop: hidden\r\nX-End: kept\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        assert!(parse_http_response(&raw[..raw.len() - 1], false, false)
            .unwrap()
            .is_none());
        let response = parse_http_response(raw, false, false).unwrap().unwrap();
        assert!(!response.headers().contains_key("x-hop"));
        assert!(!response.headers().contains_key("transfer-encoding"));
        assert_eq!(response.headers()["x-end"], "kept");
        assert_eq!(
            to_bytes(response.into_body(), 100).await.unwrap().as_ref(),
            b"abc"
        );
    }

    type TestSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    fn identity(seed: u8, machine_id: &str) -> crate::remote::auth::MachineIdentity {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        crate::remote::auth::MachineIdentity {
            machine_id: machine_id.into(),
            display_name: machine_id.into(),
            public_key: STANDARD.encode(key.verifying_key().to_bytes()),
            private_key: STANDARD.encode(key.to_bytes()),
        }
    }

    async fn receive_json<T: serde::de::DeserializeOwned>(socket: &mut TestSocket) -> T {
        loop {
            let frame = timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            // Keepalive replies (tungstenite's automatic Pong plus the relay's own) carry no JSON.
            if matches!(frame, TMessage::Ping(_) | TMessage::Pong(_)) {
                continue;
            }
            return serde_json::from_str(frame.to_text().unwrap()).unwrap();
        }
    }

    async fn authenticate(
        base: &str,
        identity: &crate::remote::auth::MachineIdentity,
        wrong_signature: bool,
        stale: bool,
    ) -> (TestSocket, ControlAuthResponse) {
        authenticate_with_token(
            base,
            identity,
            wrong_signature,
            stale,
            Some("test-machine-token"),
        )
        .await
    }

    /// A control signature must be bound to the relay that issued the challenge.
    ///
    /// With a constant audience shared by every deployment, a signature captured by
    /// one relay authenticates the same machine on another. The relay announces its
    /// audience and requires it in the transcript, so a signature minted for a
    /// different relay is refused even though nonce, timestamp and key are valid.
    #[tokio::test]
    async fn a_control_signature_minted_for_another_relay_is_refused() {
        let identity = identity(9, "audience-machine");
        let store = tempfile::tempdir().unwrap();
        // This relay identifies itself as a specific origin rather than the shared
        // legacy constant.
        let state = RelayState::new_with_audience(
            vec!["enrollment".into()],
            store.path().join("keys.json"),
            "relay.example.test",
        )
        .unwrap();
        let (base, _running) = spawn_test_relay_with_state(state).await;

        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        assert_eq!(
            challenge.audience.as_deref(),
            Some("relay.example.test"),
            "the relay must announce the audience it will verify"
        );

        // An attacker replays a signature minted against a DIFFERENT relay, reusing
        // this relay's live nonce and timestamp.
        let auth = ControlAuth {
            enrollment_token: Some("enrollment".into()),
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            timestamp: challenge.timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                &identity,
                "relay.attacker.test",
                &challenge.nonce,
                challenge.timestamp,
            )
            .unwrap(),
            device_key: None,
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let response: ControlAuthResponse = receive_json(&mut socket).await;
        assert!(
            !response.success,
            "a signature minted for another relay must not authenticate here"
        );

        // The same machine authenticates when it signs THIS relay's audience.
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        let auth = ControlAuth {
            enrollment_token: Some("enrollment".into()),
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            timestamp: challenge.timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                &identity,
                challenge.audience.as_deref().unwrap(),
                &challenge.nonce,
                challenge.timestamp,
            )
            .unwrap(),
            device_key: None,
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let response: ControlAuthResponse = receive_json(&mut socket).await;
        assert!(
            response.success,
            "signing the announced audience must authenticate"
        );
    }

    async fn authenticate_with_token(
        base: &str,
        identity: &crate::remote::auth::MachineIdentity,
        wrong_signature: bool,
        stale: bool,
        enrollment_token: Option<&str>,
    ) -> (TestSocket, ControlAuthResponse) {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        let timestamp = if stale {
            challenge.timestamp - 61
        } else {
            challenge.timestamp
        };
        let auth = ControlAuth {
            enrollment_token: enrollment_token.map(str::to_owned),
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                identity,
                "relay",
                if wrong_signature {
                    "different-nonce"
                } else {
                    &challenge.nonce
                },
                timestamp,
            )
            .unwrap(),
            device_key: None,
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let response = receive_json(&mut socket).await;
        (socket, response)
    }

    async fn allocate(socket: &mut TestSocket) -> IncomingSessionNotice {
        socket
            .send(TMessage::Text(r#"{"type":"AllocateSession"}"#.into()))
            .await
            .unwrap();
        receive_json(socket).await
    }

    #[test]
    fn test_control_challenge_domain_separation() {
        use crate::remote::auth::{sign_challenge, sign_control_challenge};
        let owner = identity(1, "machine-a");
        let signature = sign_control_challenge(&owner, "relay", "nonce", 42).unwrap();
        assert!(verify_control_challenge(
            &owner.public_key,
            "machine-a",
            "relay",
            "nonce",
            42,
            &signature
        ));
        for (machine, audience, nonce, timestamp) in [
            ("machine-b", "relay", "nonce", 42),
            ("machine-a", "gateway", "nonce", 42),
            ("machine-a", "relay", "different", 42),
            ("machine-a", "relay", "nonce", 43),
        ] {
            assert!(!verify_control_challenge(
                &owner.public_key,
                machine,
                audience,
                nonce,
                timestamp,
                &signature
            ));
        }
        let legacy = sign_challenge(&owner, "nonce", 42).unwrap();
        assert!(!verify_control_challenge(
            &owner.public_key,
            "machine-a",
            "relay",
            "nonce",
            42,
            &legacy
        ));
    }

    #[tokio::test]
    async fn test_machine_ownership_survives_restart_and_private_enrollment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine_keys.json");
        let state = RelayState::new_with_key_store(vec!["enroll".into()], &path).unwrap();
        let (base, server) = spawn_test_relay_with_state(state).await;
        let owner = identity(1, "durable-machine");
        for token in [None, Some("wrong")] {
            let (_, response) = authenticate_with_token(&base, &owner, false, false, token).await;
            assert!(!response.success);
            assert!(!path.exists());
        }
        let (mut socket, response) =
            authenticate_with_token(&base, &owner, false, false, Some("enroll")).await;
        assert!(response.success);
        allocate(&mut socket).await;
        socket.close(None).await.unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        let state = RelayState::new_with_key_store(vec!["enroll".into()], &path).unwrap();
        let (base, server) = spawn_test_relay_with_state(state).await;
        let (mut socket, response) =
            authenticate_with_token(&base, &owner, false, false, None).await;
        assert!(response.success);
        allocate(&mut socket).await;
        let impostor = identity(2, "durable-machine");
        let (_, response) =
            authenticate_with_token(&base, &impostor, false, false, Some("enroll")).await;
        assert!(!response.success);
        let outsider = identity(3, "unlisted-machine");
        let (_, response) = authenticate_with_token(&base, &outsider, false, false, None).await;
        assert!(!response.success);
        server.abort();
    }

    #[test]
    fn test_key_store_corruption_and_write_failure_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine_keys.json");
        std::fs::write(&path, b"not json").unwrap();
        assert!(RelayState::new_with_key_store(vec![], &path).is_err());
        let blocked = dir.path().join("blocked");
        let state = RelayState::new_with_key_store(vec![], blocked.join("keys.json")).unwrap();
        std::fs::write(&blocked, b"not a directory").unwrap();
        let auth = ControlAuth {
            enrollment_token: None,
            machine_id: "machine".into(),
            display_name: "test".into(),
            public_key: identity(1, "machine").public_key,
            signature: String::new(),
            timestamp: 0,
            device_key: None,
        };
        assert!(state.bind_machine_key(&auth).is_err());
        assert!(state.inner.machine_public_keys.lock().is_empty());
    }

    #[tokio::test]
    async fn a_server_side_bind_failure_does_not_count_toward_the_ip_lockout() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        let state = RelayState::new_with_key_store(vec![], blocked.join("keys.json")).unwrap();
        // The key store's directory cannot be created, so every bind fails on the relay's side.
        std::fs::write(&blocked, b"not a directory").unwrap();
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..6 {
            let (_, response) =
                authenticate(&base, &identity(39, "disk-machine"), false, false).await;
            assert!(!response.success);
            assert!(response.error.unwrap().starts_with("Failed to "));
        }
        {
            let admission = state.inner.admission.lock();
            let tracker = &admission[&ip];
            assert_eq!(tracker.failures, 0);
            assert!(tracker.locked_until.is_none());
        }
        // A bad signature still counts.
        let (_, response) = authenticate(&base, &identity(39, "disk-machine"), true, false).await;
        assert!(!response.success);
        assert_eq!(state.inner.admission.lock()[&ip].failures, 1);
        server.abort();
    }

    #[tokio::test]
    async fn a_keepalive_before_control_auth_does_not_fail_the_handshake() {
        let (base, server) = spawn_test_relay().await;
        let identity = identity(45, "pinging-machine");
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        socket
            .send(TMessage::Ping(b"early".to_vec().into()))
            .await
            .unwrap();
        socket
            .send(TMessage::Pong(b"early".to_vec().into()))
            .await
            .unwrap();
        let auth = ControlAuth {
            enrollment_token: Some("test-machine-token".into()),
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            timestamp: challenge.timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                &identity,
                "relay",
                &challenge.nonce,
                challenge.timestamp,
            )
            .unwrap(),
            device_key: None,
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        // The relay answers the Ping with a Pong; skip it to reach the auth response.
        let response = loop {
            match timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                TMessage::Text(text) => {
                    break serde_json::from_str::<ControlAuthResponse>(&text).unwrap()
                }
                _ => continue,
            }
        };
        assert!(response.success, "{:?}", response.error);
        server.abort();
    }

    #[tokio::test]
    async fn a_silent_control_socket_is_closed_and_unregistered() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (mut daemon, auth) =
            authenticate(&base, &identity(46, "silent_machine"), false, false).await;
        assert!(auth.success);
        control_barrier(&mut daemon).await;
        // The socket task owns the grant receiver; it is dropped only after the task has
        // unregistered, so the sender closing is the signal that the registration is gone.
        let grant = state.inner.grant_channels.lock()["silent_machine"].clone();
        // Paused time auto-advances to the idle deadline once the relay waits on it.
        tokio::time::pause();
        assert_close(&mut daemon, 1001, "control channel idle").await;
        tokio::time::resume();
        timeout(Duration::from_secs(5), grant.closed())
            .await
            .unwrap();
        assert!(!state
            .inner
            .control_channels
            .lock()
            .contains_key("silent_machine"));
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_ed25519_control_handshake_success() {
        let (base, server) = spawn_test_relay().await;
        let (mut socket, response) =
            authenticate(&base, &identity(1, "machine-a"), false, false).await;
        assert!(response.success);
        assert!(response.error.is_none());
        let notice = allocate(&mut socket).await;
        assert!(uuid::Uuid::parse_str(&notice.session_id).is_ok());
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/{}", notice.session_id))
                .await
                .unwrap();
        client
            .send(TMessage::Text("authenticated tunnel".into()))
            .await
            .unwrap();
        let frame = timeout(Duration::from_secs(5), data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame.to_text().unwrap(), "authenticated tunnel");
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_ed25519_control_handshake_wrong_sig_rejected() {
        let (base, server) = spawn_test_relay().await;
        let (mut socket, response) =
            authenticate(&base, &identity(1, "machine-a"), true, false).await;
        assert!(!response.success);
        assert!(response.error.is_some());
        assert!(matches!(
            timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap(),
            Some(Ok(TMessage::Close(_))) | None
        ));
        // A failed proof must not claim the ID.
        let (_, response) = authenticate(&base, &identity(2, "machine-a"), false, false).await;
        assert!(response.success);
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_ed25519_stale_timestamp_rejected() {
        let (base, server) = spawn_test_relay().await;
        let (_, response) = authenticate(&base, &identity(1, "machine-a"), false, true).await;
        assert!(!response.success);
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_machine_hijack_with_different_key_fails() {
        let (base, server) = spawn_test_relay().await;
        let owner = identity(1, "machine-a");
        let (mut original, response) = authenticate(&base, &owner, false, false).await;
        assert!(response.success);
        let (_, response) = authenticate(&base, &identity(2, "machine-a"), false, false).await;
        assert!(!response.success);
        allocate(&mut original).await;
        original.close(None).await.unwrap();
        let (_, response) = authenticate(&base, &identity(2, "machine-a"), false, false).await;
        assert!(!response.success);
        let (mut replacement, response) = authenticate(&base, &owner, false, false).await;
        assert!(response.success);
        allocate(&mut replacement).await;
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_multi_machine_concurrent_registration() {
        let (base, server) = spawn_test_relay().await;
        let a = identity(1, "machine-a");
        let b = identity(2, "machine-b");
        let ((mut first, a), (mut second, b)) = tokio::join!(
            authenticate(&base, &a, false, false),
            authenticate(&base, &b, false, false),
        );
        assert!(a.success && b.success);
        let (a, b) = tokio::join!(allocate(&mut first), allocate(&mut second));
        assert_ne!(a.session_id, b.session_id);
        server.abort();
    }

    #[test]
    fn the_sweeper_prunes_expired_pairing_admission_trackers() {
        let state = test_state(vec![]);
        let ip: IpAddr = "192.0.2.9".parse().unwrap();
        let expired = Instant::now()
            .checked_sub(ADMISSION_WINDOW + Duration::from_secs(1))
            .unwrap();
        for map in [&state.inner.admission, &state.inner.pairing_admission] {
            map.lock().insert(
                ip,
                AttemptTracker {
                    started: expired,
                    attempts: 3,
                    failures: 3,
                    locked_until: None,
                },
            );
        }
        // Admitting another address no longer scans the map; the sweeper owns pruning.
        assert!(state.admit("192.0.2.10".parse().unwrap(), Instant::now()));
        assert!(state.inner.admission.lock().contains_key(&ip));
        state.sweep_expired_sessions();
        assert!(!state.inner.admission.lock().contains_key(&ip));
        assert!(!state.inner.pairing_admission.lock().contains_key(&ip));
    }

    #[tokio::test]
    async fn test_relay_admission_rate_limiting() {
        let state = test_state(vec![]);
        let ip = "127.0.0.1".parse().unwrap();
        let other_ip = "127.0.0.2".parse().unwrap();
        let now = Instant::now();
        for _ in 0..ADMISSION_ATTEMPTS_PER_WINDOW {
            assert!(state.admit(ip, now));
        }
        assert!(!state.admit(ip, now));
        assert!(state.admit(other_ip, now));
        assert!(state.admit(ip, now + ADMISSION_WINDOW));

        let (base, server) = spawn_test_relay().await;
        // Success resets consecutive failures without resetting the attempt cap.
        for _ in 0..4 {
            let (_, response) = authenticate(&base, &identity(1, "a"), true, false).await;
            assert!(!response.success);
        }
        let (_, response) = authenticate(&base, &identity(1, "a"), false, false).await;
        assert!(response.success);
        for _ in 0..5 {
            let error =
                tokio_tungstenite::connect_async(format!("{base}/tunnel/control?token=wrong"))
                    .await
                    .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::UNAUTHORIZED)
            );
        }
        for path in ["control", "data/unknown", "client/unknown"] {
            let error = tokio_tungstenite::connect_async(format!("{base}/tunnel/{path}"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::TOO_MANY_REQUESTS)
            );
        }
        server.abort();

        let (base, server) = spawn_test_relay().await;
        for _ in 0..ADMISSION_ATTEMPTS_PER_WINDOW {
            let error = tokio_tungstenite::connect_async(format!("{base}/tunnel/client/unknown"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::NOT_FOUND)
            );
        }
        let error = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
            if response.status() == StatusCode::TOO_MANY_REQUESTS)
        );
        server.abort();
    }

    /// End-to-end integration test: starts a real relay server on an
    /// ephemeral port, connects a simulated "data" channel (standing in
    /// for the desktop daemon's side of the tunnel) and a "client"
    /// channel to the same session id, and verifies that frames sent from
    /// either side are proxied through to the other - i.e. the relay's
    /// reverse-tunnel multiplexing bridges the two independently-opened
    /// WebSocket connections into one bidirectional pipe.
    /// Reads past keepalive frames to the next frame and asserts it is the expected close.
    /// No timeout of its own: callers on paused time rely on auto-advance to reach the relay's
    /// deadline, and a real-time caller wraps the call in one.
    async fn assert_close(socket: &mut TestSocket, code: u16, reason: &str) {
        loop {
            match socket.next().await {
                Some(Ok(TMessage::Ping(_) | TMessage::Pong(_))) => continue,
                Some(Ok(TMessage::Close(Some(close)))) => {
                    assert_eq!(u16::from(close.code), code);
                    assert_eq!(close.reason.as_str(), reason);
                    return;
                }
                other => panic!("expected close {code} {reason:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_half_whose_machine_never_connects_is_closed_with_a_reason() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) = state.register_control_channel("lonely".into());
        assert!(state.notify_incoming_session("lonely", "lonely-session"));
        notices.try_recv().unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/lonely-session"))
                .await
                .unwrap();
        // Paused time auto-advances to the pairing deadline once every task is idle.
        tokio::time::pause();
        assert_close(&mut client, 1013, "machine did not connect").await;
        server.abort();
    }

    #[tokio::test]
    async fn a_session_past_its_lifetime_tells_the_browser_why() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) = state.register_control_channel("aging".into());
        assert!(state.notify_incoming_session("aging", "aging-session"));
        notices.try_recv().unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/aging-session"))
                .await
                .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/aging-session"))
                .await
                .unwrap();
        // The splice is live once a frame crosses it.
        client.send(TMessage::Text("ping".into())).await.unwrap();
        assert_eq!(
            data.next().await.unwrap().unwrap(),
            TMessage::Text("ping".into())
        );
        tokio::time::pause();
        assert_close(&mut client, 1001, "session lifetime exceeded").await;
        server.abort();
    }

    #[tokio::test]
    async fn a_browser_socket_whose_host_goes_away_is_closed_with_a_reason() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) =
            state.register_control_channel("browser-machine".into());
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        let browser = tokio::spawn({
            let base = base.clone();
            async move {
                tokio_tungstenite::connect_async(format!(
                    "{base}/host/browser-machine/api/v1/events?ticket={}",
                    ticket.ticket
                ))
                .await
                .unwrap()
                .0
            }
        });
        let notice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .unwrap()
            .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let mut browser = browser.await.unwrap();
        // The relay's inner WebSocket upgrade reaches the host; the host then goes away.
        let upgrade = timeout(Duration::from_secs(5), data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(upgrade
            .into_data()
            .starts_with(b"GET /api/v1/events HTTP/1.1\r\n"));
        data.close(None).await.unwrap();
        timeout(
            Duration::from_secs(5),
            assert_close(&mut browser, 1011, "host disconnected"),
        )
        .await
        .unwrap();
        server.abort();
    }

    // `FERRYX_RELAY_WS_SPLICE` is process-global: splice tests hold this for reading, and the
    // kill-switch test holds it for writing while it flips the variable.
    static WS_SPLICE_ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

    /// A token-mode control socket that announces "browser-machine" and advertises
    /// `capabilities` (nothing when `None`). Registered once it returns.
    async fn bridge_control(base: &str, capabilities: Option<&str>) -> TestSocket {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("{base}/tunnel/control")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert(
            "authorization",
            "Bearer test-machine-token".parse().unwrap(),
        );
        headers.insert("x-ferryx-machine-id", "browser-machine".parse().unwrap());
        if let Some(capabilities) = capabilities {
            headers.insert(DAEMON_CAPABILITIES_HEADER, capabilities.parse().unwrap());
        }
        let mut control = tokio_tungstenite::connect_async(request).await.unwrap().0;
        control_barrier(&mut control).await;
        control
    }

    /// The browser's bridge socket to "browser-machine" at `path`.
    async fn connect_browser(base: &str, path: &str, ticket: &str) -> TestSocket {
        let url = format!("{base}/host/browser-machine{path}?ticket={ticket}");
        tokio_tungstenite::connect_async(url).await.unwrap().0
    }

    /// The next message other than keepalives.
    async fn next_bridge_message(socket: &mut TestSocket) -> TMessage {
        loop {
            match timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
            {
                Some(Ok(TMessage::Ping(_) | TMessage::Pong(_))) => continue,
                Some(Ok(message)) => return message,
                other => panic!("bridge socket ended: {other:?}"),
            }
        }
    }

    fn bridge_ready(ready: bool, status: Option<u16>) -> WsBridgeReady {
        WsBridgeReady {
            v: WS_BRIDGE_VERSION,
            ready,
            status,
        }
    }

    /// Plays a ws-bridge daemon for the next session notice: checks the relay's
    /// `WsBridgeOpen` for `target`, answers `ready` and returns the data half and session id.
    async fn accept_ws_bridge(
        base: &str,
        control: &mut TestSocket,
        target: &str,
        ready: WsBridgeReady,
    ) -> (TestSocket, String) {
        let notice: IncomingSessionNotice = receive_json(control).await;
        assert!(notice.ws_bridge && !notice.opaque, "{notice:?}");
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let open = next_bridge_message(&mut data).await;
        let open: WsBridgeOpen = serde_json::from_str(open.to_text().unwrap()).unwrap();
        assert_eq!(
            open,
            WsBridgeOpen {
                v: WS_BRIDGE_VERSION,
                target: target.into(),
                authorization: "Bearer test-device-token".into(),
            }
        );
        let answer = serde_json::to_string(&ready).unwrap();
        data.send(TMessage::Text(answer.into())).await.unwrap();
        (data, notice.session_id)
    }

    /// Opens a browser bridge at `path` against a ws-bridge daemon that answers `ready`.
    async fn open_ws_bridge(
        state: &RelayState,
        base: &str,
        control: &mut TestSocket,
        path: &str,
        ready: WsBridgeReady,
    ) -> (TestSocket, TestSocket, String) {
        let ticket = issue_test_ticket(state, path).await;
        let (browser, (data, session_id)) = tokio::join!(
            connect_browser(base, path, &ticket.ticket),
            accept_ws_bridge(base, control, path, ready),
        );
        (browser, data, session_id)
    }

    /// Plays a legacy daemon for the next notice on a duplex bridge: the data half receives the
    /// relay's inner WebSocket upgrade for `path`.
    async fn expect_duplex_upgrade(base: &str, notice: IncomingSessionNotice, path: &str) {
        assert!(!notice.ws_bridge && !notice.opaque, "{notice:?}");
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let upgrade = next_bridge_message(&mut data).await.into_data();
        assert!(upgrade.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
    }

    #[tokio::test]
    async fn ws_bridge_session_splices_frames_end_to_end() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some("futureCapV9, wsBridgeV1, wsBridgeV2")).await;
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let path = "/api/v1/terminal/t1";
        let (mut browser, mut data, _) =
            open_ws_bridge(&state, &base, &mut control, path, bridge_ready(true, None)).await;
        for frame in [
            TMessage::Text("input".into()),
            TMessage::Binary(vec![0, 1, 255].into()),
        ] {
            browser.send(frame.clone()).await.unwrap();
            assert_eq!(next_bridge_message(&mut data).await, frame);
            data.send(frame.clone()).await.unwrap();
            assert_eq!(next_bridge_message(&mut browser).await, frame);
        }
        let close = tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: 4001.into(),
            reason: "bye".into(),
        };
        data.send(TMessage::Close(Some(close))).await.unwrap();
        timeout(
            Duration::from_secs(5),
            assert_close(&mut browser, 4001, "bye"),
        )
        .await
        .unwrap();
        assert_eq!(
            state.inner.duplex_bridges.load(Ordering::Relaxed),
            0,
            "a ws-bridge session never runs the duplex WebSocket client"
        );
        server.abort();
    }

    #[tokio::test]
    async fn legacy_daemon_keeps_duplex_bridge() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, None).await;
        assert!(!state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        let (_browser, ()) = tokio::join!(
            connect_browser(&base, "/api/v1/events", &ticket.ticket),
            async {
                let notice = receive_json(&mut control).await;
                expect_duplex_upgrade(&base, notice, "/api/v1/events").await;
            },
        );
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// The web client (since v2026.1214.1) asks every gateway terminal socket for sequenced
    /// input with `inputAck=1`. The relay must admit the key and pass it on: a host without
    /// `inputAckV1` ignores it, and refusing it here fails every browser terminal before the
    /// upgrade.
    #[tokio::test]
    async fn web_client_terminal_query_reaches_a_legacy_daemon_with_input_ack() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, None).await;
        let path = "/api/v1/terminal/t1";
        let ticket = issue_test_ticket(&state, path).await;
        let query = "render=grid&cols=80&rows=24&inputAck=1";
        let url = format!(
            "{base}/host/browser-machine{path}?ticket={}&{query}",
            ticket.ticket
        );
        let (_browser, ()) = tokio::join!(
            async { tokio_tungstenite::connect_async(url).await.unwrap().0 },
            async {
                let notice = receive_json(&mut control).await;
                expect_duplex_upgrade(&base, notice, &format!("{path}?{query}")).await;
            },
        );
        server.abort();
    }

    /// A released daemon (v2026.1216.1) advertises `wsBridgeV1` without the batched bridge.
    #[tokio::test]
    async fn unbatched_ws_bridge_v1_daemon_keeps_duplex_bridge() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITY)).await;
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_CAPABILITY));
        assert!(!state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let ticket = issue_test_ticket(&state, "/api/v1/terminal/t1").await;
        let (_browser, ()) = tokio::join!(
            connect_browser(&base, "/api/v1/terminal/t1", &ticket.ticket),
            async {
                let notice = receive_json(&mut control).await;
                expect_duplex_upgrade(&base, notice, "/api/v1/terminal/t1").await;
            },
        );
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// The batched daemon's header still carries `wsBridgeV1`, so a relay that predates
    /// `wsBridgeV2` keeps splicing for it, while this relay keys the splice on `wsBridgeV2`.
    #[tokio::test]
    async fn batched_daemon_header_splices_here_and_on_a_v1_relay() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_CAPABILITY));
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let path = "/api/v1/terminal/t1";
        let (mut browser, mut data, _) =
            open_ws_bridge(&state, &base, &mut control, path, bridge_ready(true, None)).await;
        data.send(TMessage::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        assert_eq!(
            next_bridge_message(&mut browser).await,
            TMessage::Binary(vec![1, 2, 3].into())
        );
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 0);
        server.abort();
    }

    #[tokio::test]
    async fn ws_splice_kill_switch_keeps_duplex_bridge() {
        let _env = WS_SPLICE_ENV_LOCK.write().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        unsafe {
            std::env::set_var("FERRYX_RELAY_WS_SPLICE", "0");
        }
        let (_browser, ()) = tokio::join!(
            connect_browser(&base, "/api/v1/events", &ticket.ticket),
            async {
                let notice = receive_json(&mut control).await;
                expect_duplex_upgrade(&base, notice, "/api/v1/events").await;
            },
        );
        unsafe {
            std::env::remove_var("FERRYX_RELAY_WS_SPLICE");
        }
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn ws_bridge_refusal_closes_browser_with_host_disconnected() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        let refused = bridge_ready(false, Some(403));
        let (mut browser, _data, _) =
            open_ws_bridge(&state, &base, &mut control, "/api/v1/events", refused).await;
        timeout(
            Duration::from_secs(5),
            assert_close(&mut browser, 1011, "host disconnected"),
        )
        .await
        .unwrap();
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 0);
        server.abort();
    }

    #[tokio::test]
    async fn ws_bridge_suspension_closes_with_remote_suspended_reason() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        let path = "/api/v1/events";
        let (mut browser, mut data, session_id) =
            open_ws_bridge(&state, &base, &mut control, path, bridge_ready(true, None)).await;
        // The splice is live once a frame crosses it.
        data.send(TMessage::Text("event".into())).await.unwrap();
        assert_eq!(
            next_bridge_message(&mut browser).await,
            TMessage::Text("event".into())
        );
        let signal = state
            .inner
            .pending_sessions
            .lock()
            .get(&session_id)
            .map(|entry| Arc::clone(&entry.suspension))
            .expect("a live splice keeps its session registered");
        signal.send_replace(Some(SUSPENSION_REASON.to_string()));
        timeout(
            Duration::from_secs(5),
            assert_close(&mut browser, 1008, SUSPENSION_REASON),
        )
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn ws_bridge_browser_route_accepts_4mib_message_on_data_half() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        let path = "/api/v1/browser/b1";
        let (mut browser, mut data, session_id) =
            open_ws_bridge(&state, &base, &mut control, path, bridge_ready(true, None)).await;
        assert_eq!(
            state.session_data_max_message(&session_id),
            WS_BRIDGE_DATA_MAX_MESSAGE
        );
        let frame: Vec<u8> = (0..WS_BRIDGE_DATA_MAX_MESSAGE)
            .map(|i| (i % 251) as u8)
            .collect();
        data.send(TMessage::Binary(frame.clone().into()))
            .await
            .unwrap();
        assert_eq!(
            next_bridge_message(&mut browser).await,
            TMessage::Binary(frame.into())
        );
        server.abort();
    }

    #[tokio::test]
    async fn ws_bridge_terminal_replay_512kib_snapshot_passes() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let mut control = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        let path = "/api/v1/terminal/replay";
        let (mut browser, mut data, _) =
            open_ws_bridge(&state, &base, &mut control, path, bridge_ready(true, None)).await;
        // One snapshot message carrying the whole 512 KiB history ring.
        let snapshot: Vec<u8> = (0..512 * 1024).map(|i| (i % 253) as u8).collect();
        data.send(TMessage::Binary(snapshot.clone().into()))
            .await
            .unwrap();
        assert_eq!(
            next_bridge_message(&mut browser).await,
            TMessage::Binary(snapshot.into())
        );
        server.abort();
    }

    #[tokio::test]
    async fn non_bridge_data_half_keeps_64kib_limit() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) = state.register_control_channel("plain".into());
        assert!(state.notify_incoming_session("plain", "plain-session"));
        assert!(!notices.try_recv().unwrap().ws_bridge);
        assert_eq!(
            state.session_data_max_message("plain-session"),
            MAX_MESSAGE_SIZE
        );
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/plain-session"))
                .await
                .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/plain-session"))
                .await
                .unwrap();
        // The splice is live once a frame crosses it.
        client.send(TMessage::Text("ping".into())).await.unwrap();
        assert_eq!(
            next_bridge_message(&mut data).await,
            TMessage::Text("ping".into())
        );
        let largest = vec![7u8; MAX_MESSAGE_SIZE];
        data.send(TMessage::Binary(largest.clone().into()))
            .await
            .unwrap();
        assert_eq!(
            next_bridge_message(&mut client).await,
            TMessage::Binary(largest.into())
        );
        let _ = data
            .send(TMessage::Binary(vec![8u8; MAX_MESSAGE_SIZE + 1].into()))
            .await;
        let after = timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap();
        assert!(
            !matches!(after, Some(Ok(TMessage::Binary(_)))),
            "a message over 64 KiB must not cross a non-bridge splice: {after:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn capabilities_cleared_on_new_control_generation() {
        let _env = WS_SPLICE_ENV_LOCK.read().await;
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let _advertising = bridge_control(&base, Some(DAEMON_WS_BRIDGE_CAPABILITIES)).await;
        let first = state.inner.control_channels.lock()["browser-machine"].generation;
        assert!(state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        // The machine reconnects under a new generation that advertises nothing.
        let (second, mut notices, _grants) =
            state.register_control_channel("browser-machine".into());
        assert_ne!(second, first);
        assert!(!state.machine_supports("browser-machine", DAEMON_WS_BRIDGE_BATCHED_CAPABILITY));
        let ticket = issue_test_ticket(&state, "/api/v1/events").await;
        let (_browser, ()) = tokio::join!(
            connect_browser(&base, "/api/v1/events", &ticket.ticket),
            async {
                let notice = timeout(Duration::from_secs(5), notices.recv())
                    .await
                    .unwrap()
                    .unwrap();
                expect_duplex_upgrade(&base, notice, "/api/v1/events").await;
            },
        );
        assert_eq!(state.inner.duplex_bridges.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn a_burst_of_frames_crosses_the_splice_intact_and_in_order() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) = state.register_control_channel("burst".into());
        assert!(state.notify_incoming_session("burst", "burst-session"));
        notices.try_recv().unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/burst-session"))
                .await
                .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/burst-session"))
                .await
                .unwrap();
        // More frames than one unflushed batch, queued before any is read.
        for n in 0..200u32 {
            client
                .feed(TMessage::Binary(n.to_be_bytes().to_vec().into()))
                .await
                .unwrap();
        }
        client.flush().await.unwrap();
        for n in 0..200u32 {
            let frame = timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(frame.into_data().as_ref(), n.to_be_bytes().as_slice());
        }
        // A lone frame after the burst is flushed without another frame behind it.
        client.send(TMessage::Text("tail".into())).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TMessage::Text("tail".into())
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_last_frame_before_the_host_drops_its_socket_still_reaches_the_client() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (_generation, mut notices, _grants) = state.register_control_channel("abrupt".into());
        assert!(state.notify_incoming_session("abrupt", "abrupt-session"));
        notices.try_recv().unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/abrupt-session"))
                .await
                .unwrap();
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/abrupt-session"))
                .await
                .unwrap();
        // The splice is live once a frame crosses it.
        client.send(TMessage::Text("hello".into())).await.unwrap();
        assert_eq!(
            data.next().await.unwrap().unwrap(),
            TMessage::Text("hello".into())
        );
        // The host answers and drops its socket without a close handshake, as a daemon task
        // that returns right after its last send does. The relay reads the frame and the
        // abrupt end together; the frame it already queued must still be delivered.
        data.send(TMessage::Binary(b"last reply".to_vec().into()))
            .await
            .unwrap();
        drop(data);
        let reply = loop {
            match timeout(Duration::from_secs(5), client.next())
                .await
                .unwrap()
            {
                Some(Ok(TMessage::Ping(_) | TMessage::Pong(_))) => continue,
                other => break other,
            }
        };
        assert_eq!(reply.unwrap().unwrap().into_data().as_ref(), b"last reply");
        server.abort();
    }

    #[tokio::test]
    async fn test_relay_reverse_tunnel_multiplex() {
        let (base_url, _server) = spawn_test_relay().await;
        let (mut control, _) = tokio_tungstenite::connect_async(format!(
            "{base_url}/tunnel/control?token=test-machine-token"
        ))
        .await
        .unwrap();
        control
            .send(TMessage::Text(r#"{"type":"AllocateSession"}"#.into()))
            .await
            .unwrap();
        let notice = timeout(Duration::from_secs(5), control.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let notice: IncomingSessionNotice =
            serde_json::from_str(notice.to_text().unwrap()).unwrap();
        let session_id = notice.session_id;

        let data_url = format!("{base_url}/tunnel/data/{session_id}");
        let client_url = format!("{base_url}/tunnel/client/{session_id}");

        // Open the "data" half first (simulating the desktop daemon
        // opening its data channel in response to a control-channel
        // notification). It will sit in the pending registry until the
        // client half connects.
        let (mut data_socket, _) = tokio_tungstenite::connect_async(&data_url)
            .await
            .expect("data channel should connect");

        // Now open the "client" half for the same session id. This should
        // be paired with the waiting data half and the relay should start
        // proxying frames between them.
        let (mut client_socket, _) = tokio_tungstenite::connect_async(&client_url)
            .await
            .expect("client channel should connect");

        for url in [&data_url, &client_url] {
            let error = tokio_tungstenite::connect_async(url).await.unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::CONFLICT)
            );
        }

        // client -> data
        client_socket
            .send(TMessage::Text("hello from client".into()))
            .await
            .expect("client send should succeed");

        let received = tokio::time::timeout(Duration::from_secs(5), data_socket.next())
            .await
            .expect("data side should receive client frame before timeout")
            .expect("data socket stream should not end")
            .expect("data socket frame should not error");
        match received {
            TMessage::Text(text) => assert_eq!(text, "hello from client"),
            other => panic!("expected text frame relayed from client, got {other:?}"),
        }

        // data -> client (bidirectional echo path back the other way)
        data_socket
            .send(TMessage::Text("hello from data".into()))
            .await
            .expect("data send should succeed");

        let received = tokio::time::timeout(Duration::from_secs(5), client_socket.next())
            .await
            .expect("client side should receive data frame before timeout")
            .expect("client socket stream should not end")
            .expect("client socket frame should not error");
        match received {
            TMessage::Text(text) => assert_eq!(text, "hello from data"),
            other => panic!("expected text frame relayed from data channel, got {other:?}"),
        }

        // Round-trip a second message each way to confirm the bridge
        // stays open for more than a single exchange (i.e. it is a
        // genuine bidirectional proxy, not a one-shot handoff).
        client_socket
            .send(TMessage::Text("second client message".into()))
            .await
            .expect("second client send should succeed");
        let received = tokio::time::timeout(Duration::from_secs(5), data_socket.next())
            .await
            .expect("data side should receive second client frame before timeout")
            .expect("data socket stream should not end")
            .expect("data socket frame should not error");
        match received {
            TMessage::Text(text) => assert_eq!(text, "second client message"),
            other => panic!("expected second text frame relayed from client, got {other:?}"),
        }

        let _ = client_socket.close(None).await;
        let _ = data_socket.close(None).await;
        _server.abort();
    }

    #[tokio::test]
    async fn test_relay_unissued_session_rejected() {
        let (base, server) = spawn_test_relay().await;
        for half in ["data", "client"] {
            let error = tokio_tungstenite::connect_async(format!("{base}/tunnel/{half}/unissued"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::NOT_FOUND)
            );
        }
        server.abort();
    }

    #[test]
    fn test_relay_generation_safe_cleanup_and_limits() {
        let state = test_state(vec!["tok".into()]);
        assert!(!state.notify_incoming_session("tok", "missing-control"));
        let (old, _old_rx, _grants) = state.register_control_channel("tok".into());
        let (new, mut rx, _grants) = state.register_control_channel("tok".into());
        state.unregister_control_channel("tok", old);
        assert!(!state.issue_session("tok", "stale", Some(old), false));
        assert!(state.notify_incoming_session("tok", "session"));
        rx.try_recv().unwrap();
        let (generation, waiting) = state.reserve_half("session", HalfKind::Data).unwrap();
        assert!(matches!(
            state.reserve_half("session", HalfKind::Data),
            Err(StatusCode::CONFLICT)
        ));
        state.remove_pending("session", generation);
        drop(waiting);
        assert!(state.notify_incoming_session("tok", "session"));
        rx.try_recv().unwrap();
        state.remove_pending("session", generation);
        let (_, waiting) = state.reserve_half("session", HalfKind::Client).unwrap();
        let (_, handoff) = state.reserve_half("session", HalfKind::Data).unwrap();
        assert!(matches!(
            state.reserve_half("session", HalfKind::Client),
            Err(StatusCode::CONFLICT)
        ));
        // The paired "session" above is active and no longer charges the waiting budget.
        for n in 0..MAX_PENDING_SESSIONS_PER_MACHINE {
            assert!(state.notify_incoming_session("tok", &format!("session-{n}")));
            rx.try_recv().unwrap();
        }
        assert!(!state.notify_incoming_session("tok", "overflow"));
        state.unregister_control_channel("tok", new);
        assert!(!state.notify_incoming_session("tok", "no-control"));
        drop((waiting, handoff));
    }

    #[test]
    fn paired_sessions_do_not_consume_the_waiting_budget() {
        let state = test_state(vec![]);
        let mut receivers = Vec::new();
        let mut generations = HashMap::new();
        for machine in 0..=(MAX_PENDING_SESSIONS / MAX_PENDING_SESSIONS_PER_MACHINE) {
            let name = format!("machine-{machine}");
            let (generation, rx, grants) = state.register_control_channel(name.clone());
            generations.insert(name, generation);
            receivers.push((rx, grants));
        }
        // Fill machine-0 with live (paired) sessions well past the per-machine waiting cap.
        for n in 0..(MAX_PENDING_SESSIONS_PER_MACHINE * 2) {
            let id = format!("live-{n}");
            assert_eq!(
                state.try_issue_session_of_kind("machine-0", &id, None, false, SessionKind::Http),
                Ok(())
            );
            state
                .inner
                .pending_sessions
                .lock()
                .get_mut(&id)
                .unwrap()
                .active = true;
            receivers[0].0.try_recv().unwrap();
        }
        // Waiting sessions are capped per machine with a typed reason.
        for n in 0..MAX_PENDING_SESSIONS_PER_MACHINE {
            assert!(state.notify_incoming_session("machine-0", &format!("wait-{n}")));
        }
        assert_eq!(
            state.try_issue_session_of_kind("machine-0", "over", None, false, SessionKind::Http),
            Err(IssueRejection::Busy)
        );
        // Another machine is unaffected by machine-0's budget.
        assert!(state.notify_incoming_session("machine-1", "other"));
        assert_eq!(
            state.try_issue_session_of_kind("missing", "x", None, false, SessionKind::Http),
            Err(IssueRejection::Offline)
        );
        assert_eq!(
            state.try_issue_session_of_kind(
                "machine-1",
                "stale",
                Some(generations["machine-1"] + 1_000),
                false,
                SessionKind::Http
            ),
            Err(IssueRejection::StaleGeneration)
        );
    }

    #[tokio::test]
    async fn test_relay_cors_preflight_and_headers() {
        let (base, server) = spawn_test_relay().await;
        let http_base = base.replace("ws://", "http://");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        for (endpoint, send_origin) in [
            ("/api/v1/pair/exchange", false),
            ("/api/v1/pair/exchange", true),
            ("/host/m1/api/v1/workspace/state", false),
            ("/host/m1/api/v1/workspace/state", true),
        ] {
            let url = format!("{http_base}{endpoint}");
            let mut req = client.request(reqwest::Method::OPTIONS, &url);
            if send_origin {
                req = req.header("Origin", "https://relay.ferryx.dev");
                req = req.header("Access-Control-Request-Method", "POST");
                req = req.header(
                    "Access-Control-Request-Headers",
                    "authorization, content-type",
                );
            }
            let res = req.send().await.expect("OPTIONS request should succeed");
            assert_eq!(
                res.status(),
                reqwest::StatusCode::OK,
                "OPTIONS {endpoint} must return 200 OK"
            );
            assert_eq!(
                res.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some("*")
            );
            assert_eq!(
                res.headers()
                    .get("access-control-allow-methods")
                    .and_then(|v| v.to_str().ok()),
                Some("GET, POST, PUT, DELETE, OPTIONS")
            );
            assert_eq!(
                res.headers()
                    .get("access-control-allow-headers")
                    .and_then(|v| v.to_str().ok()),
                Some("Authorization, Content-Type, X-Device-Name, X-Requested-With, Accept, X-Ferryx-Client-Build")
            );
            assert_eq!(
                res.headers()
                    .get("access-control-max-age")
                    .and_then(|v| v.to_str().ok()),
                Some("86400")
            );
        }

        // Verify actual requests also carry the CORS headers
        let res = client
            .post(format!("{http_base}/api/v1/pair/exchange"))
            .body("{}")
            .send()
            .await
            .expect("POST request should complete");
        assert_eq!(
            res.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            res.headers()
                .get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok()),
            Some("GET, POST, PUT, DELETE, OPTIONS")
        );
        assert_eq!(
            res.headers()
                .get("access-control-allow-headers")
                .and_then(|v| v.to_str().ok()),
            Some("Authorization, Content-Type, X-Device-Name, X-Requested-With, Accept, X-Ferryx-Client-Build")
        );
        assert_eq!(
            res.headers()
                .get("access-control-max-age")
                .and_then(|v| v.to_str().ok()),
            Some("86400")
        );

        server.abort();
    }

    /// The account and grant routers are merged into the relay router *after*
    /// `Router::layer` is called, and axum only wraps the routes that exist at
    /// that moment. If the CORS middleware misses them, a browser client served
    /// from another origin (the desktop app, or the remote client hosted by the
    /// app) has every account request blocked by the preflight, so this check
    /// must fail whenever the merged routers stop receiving the layer.
    #[tokio::test]
    async fn test_merged_account_and_grant_routes_carry_cors_headers() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        for endpoint in [
            "/api/account/v1/login/request",
            "/api/account/v1/login/consume",
            "/api/account/v1/machines",
            "/api/account/v1/machines/enroll",
            "/api/v1/attach/grant",
        ] {
            let res = client
                .request(reqwest::Method::OPTIONS, format!("{http_base}{endpoint}"))
                .header("Origin", "tauri://localhost")
                .header("Access-Control-Request-Method", "POST")
                .header(
                    "Access-Control-Request-Headers",
                    "authorization, content-type",
                )
                .send()
                .await
                .expect("preflight request should complete");
            assert_eq!(
                res.status(),
                reqwest::StatusCode::OK,
                "OPTIONS {endpoint} must be answered by the CORS middleware"
            );
            assert_eq!(
                res.headers()
                    .get("access-control-allow-origin")
                    .and_then(|value| value.to_str().ok()),
                Some("*"),
                "OPTIONS {endpoint} must carry access-control-allow-origin"
            );
            let allow_headers = res
                .headers()
                .get("access-control-allow-headers")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                allow_headers.contains("content-type"),
                "OPTIONS {endpoint} must allow the content-type request header"
            );
        }

        // A real (non-preflight) account response must carry the header too,
        // otherwise the browser discards a response the server did produce.
        let res = client
            .post(format!("{http_base}/api/account/v1/login/request"))
            .header("Origin", "tauri://localhost")
            .json(&serde_json::json!({ "email": "not-an-email" }))
            .send()
            .await
            .expect("login request should complete");
        assert_eq!(res.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            res.headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("*"),
            "an account response must carry access-control-allow-origin"
        );

        server.abort();
    }

    #[tokio::test]
    async fn test_p01_regression_pair_exchange_5xx_failure_allows_retry() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let owner = identity(41, "p01_daemon_5xx");
        let (mut daemon_control, auth) = authenticate(&base, &owner, false, false).await;
        assert!(auth.success);
        register_security_pin(&mut daemon_control, "p01_daemon_5xx").await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        // 1. First attempt: client claims PIN, downstream daemon responds with 500
        let request1 = client
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .body(r#"{"pin":"123456","deviceName":"retry-client"}"#)
            .send();

        let daemon_handle_500 = async {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_control).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let _frame = timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            data.send(TMessage::Binary(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = timeout(Duration::from_secs(5), data.next()).await;
        };

        let (res1, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(request1, daemon_handle_500)
        })
        .await
        .unwrap();
        let res1 = res1.unwrap();
        assert_eq!(res1.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);

        // Pre-fix code leaves the registration in Claimed; post-fix rolls back to Ready.
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready,
            "registration must roll back to Ready after downstream 5xx failure"
        );

        // 2. Retry with the SAME PIN: downstream daemon succeeds with 200 OK
        let request2 = client
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .body(r#"{"pin":"123456","deviceName":"retry-client"}"#)
            .send();

        let base_clone = base.clone();
        let daemon_task = tokio::spawn(async move {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_control).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base_clone}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let frame = timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let raw = String::from_utf8(frame.into_data().to_vec()).unwrap();
            assert!(raw.starts_with("POST /api/v1/pair/exchange HTTP/1.1\r\n"));
            data.send(TMessage::Binary(
                b"HTTP/1.1 200 OK\r\nContent-Length: 29\r\nConnection: close\r\n\r\n{\"token\":\"test-device-token\"}"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = timeout(Duration::from_secs(5), data.next()).await;
        });

        let res2 = request2.await.unwrap();
        assert_eq!(res2.status(), reqwest::StatusCode::OK);
        assert_eq!(
            res2.text().await.unwrap(),
            r#"{"token":"test-device-token"}"#
        );
        daemon_task.await.unwrap();
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );

        server.abort();
    }

    #[tokio::test]
    async fn a_host_accepted_exchange_with_an_unreadable_answer_still_spends_the_code() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let owner = identity(43, "p01_daemon_garbled");
        let (mut daemon_control, auth) = authenticate(&base, &owner, false, false).await;
        assert!(auth.success);
        register_security_pin(&mut daemon_control, "p01_daemon_garbled").await;
        let claim = security_claim(&state, "123456");
        let host = async {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_control).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let _request = timeout(Duration::from_secs(5), data.next()).await.unwrap();
            // The host consumed the code and answered 2xx, but the body is not a token.
            data.send(TMessage::Binary(
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = timeout(Duration::from_secs(5), data.next()).await;
        };
        let (status, ()) = tokio::join!(claim, host);
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed,
            "a code the host already consumed must not be offered again"
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_p01_regression_pair_exchange_transport_error_allows_retry() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let owner = identity(42, "p01_daemon_transport");
        let (mut daemon_control, auth) = authenticate(&base, &owner, false, false).await;
        assert!(auth.success);
        register_security_pin(&mut daemon_control, "p01_daemon_transport").await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        // 1. First attempt: downstream daemon closes data connection without sending HTTP response
        let request1 = client
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .body(r#"{"pin":"123456","deviceName":"retry-client"}"#)
            .send();

        let daemon_handle_disconnect = async {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_control).await;
            let (data, _) = tokio_tungstenite::connect_async(format!(
                "{base}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            drop(data);
        };

        let (res1, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(request1, daemon_handle_disconnect)
        })
        .await
        .unwrap();
        let res1 = res1.unwrap();
        assert_eq!(res1.status(), reqwest::StatusCode::BAD_GATEWAY);

        // Pre-fix code leaves the registration in Claimed; post-fix rolls back to Ready.
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready,
            "registration must roll back to Ready after transport error"
        );

        // 2. Retry with the SAME PIN: downstream daemon succeeds with 200 OK
        let request2 = client
            .post(format!(
                "{}/api/v1/pair/exchange",
                base.replace("ws://", "http://")
            ))
            .body(r#"{"pin":"123456","deviceName":"retry-client"}"#)
            .send();

        let base_clone = base.clone();
        let daemon_task = tokio::spawn(async move {
            let notice: IncomingSessionNotice = receive_json(&mut daemon_control).await;
            let (mut data, _) = tokio_tungstenite::connect_async(format!(
                "{base_clone}/tunnel/data/{}",
                notice.session_id
            ))
            .await
            .unwrap();
            let frame = timeout(Duration::from_secs(5), data.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let raw = String::from_utf8(frame.into_data().to_vec()).unwrap();
            assert!(raw.starts_with("POST /api/v1/pair/exchange HTTP/1.1\r\n"));
            data.send(TMessage::Binary(
                b"HTTP/1.1 200 OK\r\nContent-Length: 29\r\n\r\n{\"token\":\"test-device-token\"}"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = timeout(Duration::from_secs(5), data.next()).await;
        });

        let res2 = request2.await.unwrap();
        assert_eq!(res2.status(), reqwest::StatusCode::OK);
        assert_eq!(
            res2.text().await.unwrap(),
            r#"{"token":"test-device-token"}"#
        );
        daemon_task.await.unwrap();
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );

        server.abort();
    }

    #[tokio::test]
    async fn test_p01_edge_concurrent_double_claim_exactly_one_wins() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        assert!(state
            .register_pairing(
                "machine_alpha",
                generation,
                security_registration("machine_alpha"),
            )
            .is_ok());

        let req1 = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-one".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let req2 = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-two".into(),
            installation_id: None,
            attach_public_key: None,
        };

        let ip1: IpAddr = "192.0.2.10".parse().unwrap();
        let ip2: IpAddr = "192.0.2.20".parse().unwrap();

        let state1 = state.clone();
        let state2 = state.clone();

        let (claim1, claim2) = tokio::join!(
            tokio::spawn(async move { state1.claim_pairing(ip1, &req1, None) }),
            tokio::spawn(async move { state2.claim_pairing(ip2, &req2, None) })
        );

        let res1 = claim1.unwrap();
        let res2 = claim2.unwrap();

        let one_won = (res1.is_ok() && res2.is_err()) || (res1.is_err() && res2.is_ok());
        assert!(
            one_won,
            "exactly one claim must win when two requests claim the same PIN concurrently"
        );

        let err = match (&res1, &res2) {
            (Err(e), Ok(_)) | (Ok(_), Err(e)) => *e,
            _ => panic!("exactly one claim must win"),
        };
        assert_eq!(err, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_p01_edge_rollback_must_not_resurrect_consumed() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let reg = security_registration("machine_alpha");
        assert!(state
            .register_pairing("machine_alpha", generation, reg.clone())
            .is_ok());

        let req = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-consumed".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip: IpAddr = "192.0.2.30".parse().unwrap();

        let mut claim = state
            .claim_pairing(ip, &req, None)
            .expect("claim should succeed");
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );

        let claim_fence = claim.claim_fence;
        // Downstream succeeds: commit marks registration as Consumed
        claim.commit();
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );

        // Attempt rollback (e.g. from an errant stale guard or duplicate error path)
        state.rollback_pairing("123456", &reg.pairing_token, generation, claim_fence);
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed,
            "rollback must never resurrect a Consumed registration back to Ready"
        );

        // A consumed registration cannot be claimed again
        assert_eq!(
            state.claim_pairing(ip, &req, None).err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );
    }

    #[tokio::test]
    async fn test_p01_edge_lease_expiry_enforced_after_rollback() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let reg = security_registration("machine_alpha");
        assert!(state
            .register_pairing("machine_alpha", generation, reg.clone())
            .is_ok());

        let req = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-expiry".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip: IpAddr = "192.0.2.40".parse().unwrap();

        // 1. Initial claim succeeds, downstream fails, rollback to Ready
        let mut claim = state
            .claim_pairing(ip, &req, None)
            .expect("first claim should succeed");
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );
        claim.rollback();
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready
        );

        // 2. Lease expires: inject clock advance by setting expires_at into the past (no sleep)
        state
            .inner
            .pairings
            .lock()
            .get_mut("123456")
            .unwrap()
            .registration
            .expires_at = current_time_secs() - 10;

        // 3. Retry after rollback MUST be rejected because lease expired
        let ip2: IpAddr = "192.0.2.41".parse().unwrap();
        assert_eq!(
            state.claim_pairing(ip2, &req, None).err(),
            Some(StatusCode::NOT_FOUND),
            "claim must be rejected when lease expiry is reached after rollback"
        );
    }

    #[tokio::test]
    async fn test_p01_edge_claim_rollback_when_already_expired_marks_expired() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let reg = security_registration("machine_alpha");
        assert!(state
            .register_pairing("machine_alpha", generation, reg.clone())
            .is_ok());

        let req = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-in-flight-expiry".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip: IpAddr = "192.0.2.50".parse().unwrap();

        let mut claim = state
            .claim_pairing(ip, &req, None)
            .expect("claim should succeed");
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );

        // Registration lease expires while downstream exchange was in flight
        state
            .inner
            .pairings
            .lock()
            .get_mut("123456")
            .unwrap()
            .registration
            .expires_at = current_time_secs() - 10;

        // Downstream fails, triggering rollback
        claim.rollback();

        // Expired registration must not become Ready
        assert_ne!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready,
            "expired registration must not be rolled back to Ready"
        );

        // Attempting to claim again is rejected
        assert_eq!(
            state.claim_pairing(ip, &req, None).err(),
            Some(StatusCode::NOT_FOUND)
        );
    }

    #[tokio::test]
    async fn test_p01_edge_claim_lease_timeout_allows_reclaim() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let reg = security_registration("machine_alpha");
        assert!(state
            .register_pairing("machine_alpha", generation, reg.clone())
            .is_ok());

        let req = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-abandoned".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip1: IpAddr = "192.0.2.60".parse().unwrap();
        let mut claim1 = state
            .claim_pairing(ip1, &req, None)
            .expect("first claim should succeed");
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );

        // Disarm guard so dropping claim1 doesn't invoke rollback,
        // simulating an abandoned in-flight claim lease (e.g. hung worker).
        claim1.disarm();
        drop(claim1);

        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );

        // While claim lease is still active, another claim is refused
        let ip2: IpAddr = "192.0.2.61".parse().unwrap();
        assert_eq!(
            state.claim_pairing(ip2, &req, None).err(),
            Some(StatusCode::NOT_FOUND),
            "concurrent claim must be refused while temporary lease is active"
        );

        // Inject clock / lease expiration: expire the claim lease
        state
            .inner
            .pairings
            .lock()
            .get_mut("123456")
            .unwrap()
            .claim_expires_at = Some(Instant::now() - Duration::from_secs(1));

        // Now that the temporary claim lease has expired, a subsequent claim succeeds
        let claim2 = state
            .claim_pairing(ip2, &req, None)
            .expect("claim should succeed after claim lease expiry");
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );
        assert_ne!(claim2.claim_fence, 0);
    }

    #[tokio::test]
    async fn test_p01_edge_stale_claim_fence_cannot_rollback_or_consume_newer_claim() {
        let state = test_state(vec![]);
        let (generation, _notices, _grants) =
            state.register_control_channel("machine_alpha".into());
        let reg = security_registration("machine_alpha");
        assert!(state
            .register_pairing("machine_alpha", generation, reg.clone())
            .is_ok());

        let req = PublicPairExchangeRequest {
            pin: Some("123456".into()),
            code: None,
            pairing_token: None,
            device_name: "client-fencing".into(),
            installation_id: None,
            attach_public_key: None,
        };
        let ip1: IpAddr = "192.0.2.70".parse().unwrap();
        let mut claim1 = state
            .claim_pairing(ip1, &req, None)
            .expect("first claim succeeds");
        claim1.disarm();
        let stale_fence = claim1.claim_fence;
        drop(claim1);

        // Expire first claim lease and re-claim
        state
            .inner
            .pairings
            .lock()
            .get_mut("123456")
            .unwrap()
            .claim_expires_at = Some(Instant::now() - Duration::from_secs(1));

        let ip2: IpAddr = "192.0.2.71".parse().unwrap();
        let mut claim2 = state
            .claim_pairing(ip2, &req, None)
            .expect("second claim succeeds");
        let active_fence = claim2.claim_fence;
        assert_ne!(stale_fence, active_fence);

        // Stale claim tries to roll back:
        state.rollback_pairing("123456", &reg.pairing_token, generation, stale_fence);
        // State must still be Claimed under the active fence!
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );
        assert_eq!(
            state.inner.pairings.lock()["123456"].claim_fence,
            active_fence
        );

        // Stale claim tries to consume:
        state.consume_pairing("123456", &reg.pairing_token, generation, stale_fence);
        // State must still be Claimed under active fence, NOT consumed!
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Claimed
        );

        // Active claim commits:
        claim2.commit();
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Consumed
        );
    }

    #[tokio::test]
    async fn test_relay_504_stage_discriminator_data_pairing_timeout() {
        tokio::time::pause();
        let state = test_state(vec![]);
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_stage_1".into());

        let http_fut = proxy_http(
            &state,
            "machine_stage_1",
            Some(generation),
            Method::GET,
            "/api/v1/capabilities",
            HeaderMap::new(),
            Vec::new(),
        );
        tokio::pin!(http_fut);

        let notice = tokio::select! {
            res = &mut http_fut => panic!("http_fut completed prematurely: {:?}", res.map(|r| r.status())),
            n = notices.recv() => n.expect("session notice must be pushed"),
        };
        assert!(!notice.session_id.is_empty());

        tokio::time::advance(SESSION_PAIRING_TIMEOUT + Duration::from_secs(1)).await;

        let res = http_fut
            .await
            .expect("proxy_http returns Ok(Response) for stage timeout");
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            res.headers()
                .get(RELAY_STAGE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(RELAY_STAGE_DATA_PAIRING_TIMEOUT)
        );
        state.unregister_control_channel("machine_stage_1", generation);
    }

    #[tokio::test]
    async fn a_waiter_retired_by_the_sweeper_reports_the_data_pairing_timeout() {
        let state = test_state(vec![]);
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_stage_swept".into());
        let http_fut = proxy_http(
            &state,
            "machine_stage_swept",
            Some(generation),
            Method::GET,
            "/api/v1/capabilities",
            HeaderMap::new(),
            Vec::new(),
        );
        tokio::pin!(http_fut);
        let notice = tokio::select! {
            res = &mut http_fut => panic!("completed prematurely: {:?}", res.map(|r| r.status())),
            n = notices.recv() => n.expect("session notice"),
        };
        // The sweeper retires the entry (as it does at SESSION_PAIRING_TIMEOUT) before the
        // waiter's own timer fires.
        state
            .inner
            .pending_sessions
            .lock()
            .remove(&notice.session_id);
        let res = http_fut.await.expect("stage timeout is a response");
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            res.headers()
                .get(RELAY_STAGE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(RELAY_STAGE_DATA_PAIRING_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn an_offline_machine_answers_404_with_a_typed_envelope() {
        let state = test_state(vec![]);
        let response = proxy_http(
            &state,
            "nobody-home",
            None,
            Method::GET,
            "/api/v1/capabilities",
            HeaderMap::new(),
            Vec::new(),
        )
        .await
        .expect("a relay refusal is a typed response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(response.into_body(), MAX_MESSAGE_SIZE)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["error"]["code"], "MACHINE_OFFLINE");
        assert!(relay_refusal(StatusCode::GONE).is_some());
        assert_eq!(
            relay_refusal(StatusCode::SERVICE_UNAVAILABLE)
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(relay_refusal(StatusCode::BAD_GATEWAY).is_none());
    }

    #[tokio::test]
    async fn a_budget_spent_before_any_channel_attached_reports_the_pairing_stage() {
        tokio::time::pause();
        let state = test_state(vec![]);
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_stage_budget".into());
        // A short agent-control wait's budget runs out before the pairing timeout, while the
        // machine never attaches a data channel.
        let path = "/api/v1/agent-control/sessions/s1/wait?timeoutMs=1000";
        let budget = agent_control_wait_budget(path).expect("wait path has its own budget");
        assert!(
            budget < SESSION_PAIRING_TIMEOUT,
            "the budget must expire before pairing does"
        );
        let http_fut = proxy_http(
            &state,
            "machine_stage_budget",
            Some(generation),
            Method::GET,
            path,
            HeaderMap::new(),
            Vec::new(),
        );
        tokio::pin!(http_fut);
        tokio::select! {
            res = &mut http_fut => panic!("completed prematurely: {:?}", res.map(|r| r.status())),
            n = notices.recv() => { n.expect("session notice"); }
        }
        let res = http_fut.await.expect("stage timeout is a response");
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            res.headers()
                .get(RELAY_STAGE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(RELAY_STAGE_DATA_PAIRING_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn test_relay_504_stage_discriminator_upstream_transfer_timeout() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_state(state.clone()).await;
        let (generation, mut notices, _grants) =
            state.register_control_channel("machine_stage_2".into());

        let http_fut = proxy_http(
            &state,
            "machine_stage_2",
            Some(generation),
            Method::GET,
            "/api/v1/workspace/projects",
            HeaderMap::new(),
            Vec::new(),
        );
        tokio::pin!(http_fut);

        let notice = tokio::select! {
            res = &mut http_fut => panic!("http_fut completed prematurely: {:?}", res.map(|r| r.status())),
            n = notices.recv() => n.expect("session notice must be pushed"),
        };
        let (mut data_socket, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .expect("data socket connection must succeed");

        let msg = tokio::select! {
            res = &mut http_fut => panic!("http_fut completed prematurely: {:?}", res.map(|r| r.status())),
            frame = data_socket.next() => frame.expect("data socket stream active").expect("frame ok"),
        };
        assert!(msg
            .into_data()
            .starts_with(b"GET /api/v1/workspace/projects HTTP/1.1\r\n"));

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(41)).await;

        let res = http_fut
            .await
            .expect("proxy_http returns Ok(Response) for stage timeout");
        assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            res.headers()
                .get(RELAY_STAGE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT)
        );

        state.unregister_control_channel("machine_stage_2", generation);
        server.abort();
    }

    #[tokio::test]
    async fn test_install_script_and_download_cli_routes() {
        let _guard = DOWNLOAD_DIR_ENV_LOCK.lock().await;
        let state = RelayState::new(vec!["test-machine-token".to_string()]);
        let (url, _handle) = spawn_test_relay_with_state(state).await;
        let http_url = url.replace("ws://", "http://");

        let client = reqwest::Client::new();
        let res = client
            .get(format!("{http_url}/install.sh"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let script = res.text().await.unwrap();
        assert!(
            script.contains("Ferryx CLI Installer"),
            "install.sh must be the ferryx installer script, got: {script}"
        );

        let ps1_res = client
            .get(format!("{http_url}/install.ps1"))
            .send()
            .await
            .unwrap();
        assert_eq!(ps1_res.status(), reqwest::StatusCode::OK);
        let ps1_script = ps1_res.text().await.unwrap();
        assert!(
            ps1_script.contains("ferryx-cli-windows-amd64.exe"),
            "install.ps1 must reference the windows artifact, got: {ps1_script}"
        );

        // Stage an artifact so the download route must serve bytes rather than redirect.
        let staging = tempfile::tempdir().expect("staging dir");
        let artifact_bytes = b"\x7fELF-ferryx-cli-test-bytes";
        std::fs::write(
            staging.path().join("ferryx-cli-linux-amd64"),
            artifact_bytes,
        )
        .expect("stage artifact");
        // SAFETY: this test owns the variable for the duration of the request; no other
        // test in this module reads FERRYX_DOWNLOADS_DIR.
        unsafe {
            std::env::set_var("FERRYX_DOWNLOADS_DIR", staging.path());
        }

        let staged = client
            .get(format!("{http_url}/download/ferryx-cli-linux-amd64"))
            .send()
            .await
            .expect("download request");
        assert_eq!(staged.status(), reqwest::StatusCode::OK);
        assert_eq!(
            staged
                .headers()
                .get("content-disposition")
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"ferryx-cli-linux-amd64\""),
            "the saved file keeps its artifact name (and .exe on Windows)"
        );
        assert_eq!(
            staged
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok()),
            Some(artifact_bytes.len().to_string().as_str())
        );
        let served = staged.bytes().await.expect("download body");
        assert_eq!(
            served.as_ref(),
            artifact_bytes.as_slice(),
            "download route must serve the staged artifact bytes"
        );

        unsafe {
            std::env::remove_var("FERRYX_DOWNLOADS_DIR");
        }

        // Path traversal must be rejected rather than proxied.
        let rejected = client
            .get(format!("{http_url}/download/..%2F..%2Fetc%2Fpasswd"))
            .send()
            .await
            .expect("traversal request");
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);

        // A file that exists in the staging dir must still be refused by name.
        std::fs::write(staging.path().join("private-notes.txt"), b"secret").expect("stage secret");
        unsafe {
            std::env::set_var("FERRYX_DOWNLOADS_DIR", staging.path());
        }
        let secret = client
            .get(format!("{http_url}/download/private-notes.txt"))
            .send()
            .await
            .expect("secret request");
        assert_eq!(
            secret.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "non-whitelisted artifact names must be refused even when the file exists"
        );
        unsafe {
            std::env::remove_var("FERRYX_DOWNLOADS_DIR");
        }
    }

    #[cfg(unix)]
    async fn spawn_test_download_relay_with_dirs(
        dirs: Vec<std::path::PathBuf>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let router = download_artifact_router(dirs);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("relay server exited unexpectedly");
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn downloads_are_served_only_from_an_explicit_downloads_dir() {
        assert!(super::download_candidate_dirs(None).is_empty());
        assert!(super::download_candidate_dirs(Some("".into())).is_empty());
        assert_eq!(
            super::download_candidate_dirs(Some("/srv/ferryx/downloads".into())),
            vec![std::path::PathBuf::from("/srv/ferryx/downloads")]
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_symlinked_artifact_is_not_served() {
        let outside_dir = tempfile::tempdir().expect("outside dir");
        let staging = tempfile::tempdir().expect("staging dir");
        let secret_bytes = b"secret-payload-should-not-be-served";
        let target_file = outside_dir.path().join("real-file");
        std::fs::write(&target_file, secret_bytes).expect("write target file");

        let symlink_path = staging.path().join("ferryx-cli-linux-amd64");
        std::os::unix::fs::symlink(&target_file, &symlink_path).expect("create symlink");

        let (http_url, handle) =
            spawn_test_download_relay_with_dirs(vec![staging.path().to_path_buf()]).await;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let symlink_res = client
            .get(format!("{http_url}/download/ferryx-cli-linux-amd64"))
            .send()
            .await
            .expect("download request");
        assert_ne!(
            symlink_res.status(),
            reqwest::StatusCode::OK,
            "symlink artifact must not return 200 OK"
        );
        assert_eq!(
            symlink_res.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT,
            "symlink artifact must trigger 307 redirect to GitHub fallback"
        );

        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());

        // Remove the symlink before writing the regular file so we do not overwrite into the symlink target.
        std::fs::remove_file(&symlink_path).expect("remove symlink");
        let real_artifact_bytes = b"\x7fELF-ferryx-cli-linux-amd64-real-bytes";
        std::fs::write(&symlink_path, real_artifact_bytes).expect("write regular artifact");

        let (real_http_url, real_handle) =
            spawn_test_download_relay_with_dirs(vec![staging.path().to_path_buf()]).await;

        let real_res = client
            .get(format!("{real_http_url}/download/ferryx-cli-linux-amd64"))
            .send()
            .await
            .expect("download request for regular file");
        assert_eq!(real_res.status(), reqwest::StatusCode::OK);
        let served_bytes = real_res.bytes().await.expect("download body");
        assert_eq!(
            served_bytes.as_ref(),
            real_artifact_bytes.as_slice(),
            "download route must serve genuine regular file bytes"
        );

        real_handle.abort();
        assert!(real_handle.await.unwrap_err().is_cancelled());

        // Direct shared function fallback assertion: two owned candidate dirs
        // (dir 1 has symlink, dir 2 has regular file) proves continuation through candidates.
        let fallback_symlink_dir = tempfile::tempdir().expect("fallback symlink dir");
        let fallback_regular_dir = tempfile::tempdir().expect("fallback regular dir");
        let fallback_secret = fallback_symlink_dir.path().join("secret-target");
        std::fs::write(&fallback_secret, b"fallback-secret-payload").expect("write secret");
        let fallback_symlink = fallback_symlink_dir.path().join("ferryx-cli-linux-amd64");
        std::os::unix::fs::symlink(&fallback_secret, &fallback_symlink).expect("symlink");
        let fallback_real_file = fallback_regular_dir.path().join("ferryx-cli-linux-amd64");
        let fallback_real_bytes = b"\x7fELF-fallback-real-binary";
        std::fs::write(&fallback_real_file, fallback_real_bytes).expect("write regular");

        let fallback_res = download_cli_artifact_from_candidate_dirs(
            "ferryx-cli-linux-amd64",
            vec![
                fallback_symlink_dir.path().to_path_buf(),
                fallback_regular_dir.path().to_path_buf(),
            ],
        )
        .await;
        assert_eq!(
            fallback_res.status(),
            StatusCode::OK,
            "must fall through from symlink directory to valid regular file directory"
        );
        let fallback_body = axum::body::to_bytes(fallback_res.into_body(), 64 * 1024)
            .await
            .expect("read body");
        assert_eq!(
            fallback_body.as_ref(),
            fallback_real_bytes.as_slice(),
            "must serve regular file bytes from second candidate directory"
        );
    }

    #[tokio::test]
    async fn a_multi_chunk_artifact_is_streamed_whole() {
        let staging = tempfile::tempdir().expect("staging dir");
        let artifact: Vec<u8> = (0..(200 * 1024u32)).map(|n| (n % 251) as u8).collect();
        std::fs::write(
            staging.path().join("ferryx-cli-windows-amd64.exe"),
            &artifact,
        )
        .unwrap();
        let response = download_cli_artifact_from_candidate_dirs(
            "ferryx-cli-windows-amd64.exe",
            vec![staging.path().to_path_buf()],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"ferryx-cli-windows-amd64.exe\""
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            artifact.len().to_string()
        );
        let body = axum::body::to_bytes(response.into_body(), artifact.len() + 1)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), artifact.as_slice());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn staged_checksums_and_version_routes() {
        use sha2::{Digest, Sha256};
        let staging = tempfile::tempdir().unwrap();
        let artifact = "ferryx-cli-linux-amd64";
        let payload = b"staged release payload";
        let checksum = format!("{:x}  {artifact}\n", Sha256::digest(payload));
        std::fs::write(staging.path().join(artifact), payload).unwrap();
        std::fs::write(staging.path().join("SHA256SUMS"), &checksum).unwrap();
        std::fs::write(staging.path().join("VERSION"), "2026.1112.3\n").unwrap();
        let (url, handle) =
            spawn_test_download_relay_with_dirs(vec![staging.path().to_path_buf()]).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for name in [
            "SHA256SUMS",
            "SHA256SUMS.txt",
            "ferryx-cli-linux-amd64.sha256",
        ] {
            let response = client
                .get(format!("{url}/download/{name}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await.unwrap(), checksum);
        }
        std::fs::remove_file(staging.path().join("SHA256SUMS")).unwrap();
        let response = client
            .get(format!("{url}/download/SHA256SUMS"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.unwrap(),
            checksum,
            "legacy staging must not use GitHub sums"
        );
        let response = client
            .get(format!("{url}/download/{artifact}?version=2026.1112.3"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), payload);
        let response = client
            .get(format!("{url}/download/version"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            value,
            serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "staged": "2026.1112.3"})
        );
        std::fs::remove_file(staging.path().join("VERSION")).unwrap();
        let value: serde_json::Value = client
            .get(format!("{url}/download/version"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(value["staged"].is_null());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn staged_digest_is_computed_once_per_file_version() {
        use sha2::{Digest, Sha256};
        let staging = tempfile::tempdir().unwrap();
        let artifact = "ferryx-cli-linux-amd64";
        let path = staging.path().join(artifact);
        std::fs::write(&path, b"first payload").unwrap();
        let first = staged_artifact_checksum(staging.path(), artifact)
            .await
            .unwrap();
        assert_eq!(
            first,
            format!("{:x}  {artifact}\n", Sha256::digest(b"first payload"))
        );
        assert!(
            STAGED_DIGESTS.lock().unwrap().contains_key(&path),
            "the digest is cached after the first request"
        );
        // A replaced file (new size) is hashed again rather than answered from the cache.
        std::fs::write(&path, b"a different, longer payload").unwrap();
        let second = staged_artifact_checksum(staging.path(), artifact)
            .await
            .unwrap();
        assert_eq!(
            second,
            format!(
                "{:x}  {artifact}\n",
                Sha256::digest(b"a different, longer payload")
            )
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn per_artifact_checksum_comes_from_the_staged_inventory() {
        let staging = tempfile::tempdir().unwrap();
        let artifact = "ferryx-cli-linux-amd64";
        std::fs::write(staging.path().join(artifact), b"payload").unwrap();
        // The inventory is authoritative: its line is served verbatim, without hashing the file.
        let recorded = format!("{}  {artifact}\n", "a".repeat(64));
        std::fs::write(
            staging.path().join("SHA256SUMS"),
            format!("{}  other\n{recorded}", "b".repeat(64)),
        )
        .unwrap();
        assert_eq!(
            staged_inventory_line(staging.path(), artifact)
                .await
                .as_deref(),
            Some(recorded.as_str())
        );
        let (url, handle) =
            spawn_test_download_relay_with_dirs(vec![staging.path().to_path_buf()]).await;
        let body = reqwest::get(format!("{url}/download/{artifact}.sha256"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, recorded);
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn pinned_download_redirects_and_rejects_invalid_versions() {
        let staging = tempfile::tempdir().unwrap();
        std::fs::write(
            staging.path().join("ferryx-cli-linux-amd64"),
            b"must not serve unversioned staging",
        )
        .unwrap();
        let (url, handle) =
            spawn_test_download_relay_with_dirs(vec![staging.path().to_path_buf()]).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for artifact in ["ferryx-cli-linux-amd64", "SHA256SUMS"] {
            let response = client
                .get(format!("{url}/download/{artifact}?version=2026.1112.3"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!(
                    "https://github.com/Indosaram/ferryx/releases/download/v2026.1112.3/{artifact}"
                )
            );
        }
        for invalid in [
            "",
            "v2026.1112.3",
            "2026..3",
            ".2026",
            "2026.",
            "latest",
            "../secret",
            "2026-3",
            "2026%0A",
        ] {
            let response = client
                .get(format!(
                    "{url}/download/ferryx-cli-linux-amd64?version={invalid}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "accepted {invalid:?}"
            );
        }
        std::fs::write(staging.path().join("VERSION"), "2026.1112.2").unwrap();
        let response = client
            .get(format!(
                "{url}/download/ferryx-cli-linux-amd64?version=2026.1112.3"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn downloadable_artifacts_include_cli_bundles_and_reject_unknown_names() {
        assert!(is_downloadable_artifact("ferryx-cli-linux-amd64.tar.gz"));
        assert!(is_downloadable_artifact("ferryx-cli-darwin-arm64.tar.gz"));
        assert!(is_downloadable_artifact("ferryx-cli-linux-amd64"));
        assert!(is_downloadable_artifact("ferryx-cli-darwin-arm64"));
        assert!(is_downloadable_artifact("ferryx-cli-darwin-amd64"));
        assert!(is_downloadable_artifact("ferryx-cli-darwin-amd64.tar.gz"));
        assert!(!is_downloadable_artifact(
            "../ferryx-cli-linux-amd64.tar.gz"
        ));
        assert!(!is_downloadable_artifact("ferryx-cli-unknown.tar.gz"));
    }

    async fn spawn_test_relay_with_account_state(
        state: RelayState,
        account_state: Option<Arc<crate::account::service::AccountState>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let router = relay_router_with_account(state, None, account_state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("relay server exited unexpectedly");
        });

        (format!("ws://{addr}"), handle)
    }

    /// `/healthz` is JSON (not the SPA fallback) and reports which failover role it serves.
    #[tokio::test]
    async fn healthz_reports_primary_and_standby_roles() {
        let temp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            temp.path().join("mail"),
        ));
        let account = Arc::new(crate::account::service::AccountState::new(
            temp.path().join("account"),
            "https://relay.test",
            mailer,
        ));
        let (base, handle) =
            spawn_test_relay_with_account_state(RelayState::new(vec![]), Some(account)).await;
        let url = format!("{}/healthz", base.replacen("ws://", "http://", 1));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let primary = client.get(&url).send().await.unwrap();
        assert_eq!(primary.status(), StatusCode::OK);
        let body: serde_json::Value = primary.json().await.unwrap();
        assert_eq!(body, serde_json::json!({ "ok": true, "role": "primary" }));

        std::fs::create_dir_all(temp.path().join("account")).unwrap();
        std::fs::write(
            temp.path()
                .join("account")
                .join(crate::account::store::store_sqlite::STANDBY_MARKER_FILENAME),
            b"",
        )
        .unwrap();
        let standby: serde_json::Value =
            client.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(standby["role"], "standby");
        handle.abort();
    }

    /// During a failover the commercial standby must keep admitting enrolled machines: the
    /// entitlement check evaluates without persisting, while account writes such as a new
    /// enrollment are still refused with the typed read-only error.
    #[tokio::test]
    async fn commercial_standby_accepts_enrolled_machine_control_bind_and_entitlement_check() {
        let tmp = tempfile::tempdir().unwrap();
        // Seed the primary's data (user, session, enrolled machine "owned-machine"/"pubkey-1").
        let _seeded = test_account_state(
            tmp.path(),
            "user-1",
            "session-token",
            "owned-machine",
            "other-machine",
        );
        // The same data directory, served as a commercial read-only standby.
        std::fs::write(
            tmp.path()
                .join("account")
                .join(crate::account::store::store_sqlite::STANDBY_MARKER_FILENAME),
            b"",
        )
        .unwrap();
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                Arc::new(crate::account::mailer::FileMailer::with_dir(
                    tmp.path().join("mail"),
                )),
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        assert!(account.is_read_only());

        let now = crate::account::billing::routes::billing_now();
        let entitlement =
            crate::account::billing::routes::entitlement_for_user(&account, "user-1", now)
                .expect("a standby must evaluate entitlement without writing");
        assert_ne!(
            entitlement.status,
            crate::account::billing::entitlement::EntitlementStatus::Stopped
        );

        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        state.set_account_state(account.clone());
        let enrolled = ControlAuth {
            machine_id: "owned-machine".into(),
            public_key: "pubkey-1".into(),
            display_name: "Owned Machine".into(),
            enrollment_token: None,
            signature: String::new(),
            timestamp: 0,
            device_key: Some("a".repeat(64)),
        };
        state
            .bind_machine_key(&enrolled)
            .expect("an enrolled machine must bind its control tunnel on a commercial standby");

        let (base, handle) = spawn_test_relay_with_account_state(state, Some(account)).await;
        let http = base.replacen("ws://", "http://", 1);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let enroll = client
            .post(format!("{http}/api/account/v1/machines/enroll"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(enroll.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = enroll.json().await.unwrap();
        assert_eq!(body["code"], "ACCOUNT_STORE_READ_ONLY");
        handle.abort();
    }

    /// Owner of the foreign machine in [`test_account_state`]. It needs its own `users` row
    /// because `machines.user_id` is `REFERENCES users(user_id)` and the store enables
    /// `PRAGMA foreign_keys = ON` (store_sqlite/schema.rs:11-12, 65-84).
    const OTHER_MACHINE_OWNER_ID: &str = "another-user";

    fn test_account_state(
        temp_dir: &std::path::Path,
        user_id: &str,
        session_token: &str,
        owned_machine_id: &str,
        other_machine_id: &str,
    ) -> Arc<crate::account::service::AccountState> {
        let mail_dir = temp_dir.join("mail");
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(mail_dir));
        let account = Arc::new(crate::account::service::AccountState::new(
            temp_dir.join("account"),
            "https://relay.test",
            mailer,
        ));
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "test@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(session_token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                // The foreign machine below is owned by a different user, so that user must exist
                // before the machine row is written (foreign key) and its email must differ from
                // the primary user's (unique index on users.email).
                store.users.insert(
                    OTHER_MACHINE_OWNER_ID.into(),
                    crate::account::store::UserRecord {
                        user_id: OTHER_MACHINE_OWNER_ID.into(),
                        email: "other-owner@example.com".into(),
                        created_at: now,
                    },
                );
                store.machines.insert(
                    "rec-owned".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-owned".into(),
                        owner_user_id: user_id.into(),
                        machine_id: owned_machine_id.into(),
                        display_name: "Owned Machine".into(),
                        public_key: "pubkey-1".into(),
                        attach_public_key: "attachkey-1".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                store.machines.insert(
                    "rec-other".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-other".into(),
                        owner_user_id: OTHER_MACHINE_OWNER_ID.into(),
                        machine_id: other_machine_id.into(),
                        display_name: "Other Machine".into(),
                        public_key: "pubkey-2".into(),
                        attach_public_key: "attachkey-2".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .expect("setup test account store");
        account
    }

    #[tokio::test]
    async fn test_attach_session_success_for_owned_machine() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(token)
            .json(&serde_json::json!({ "machineId": "owned-machine" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        let session_id = body["sessionId"].as_str().expect("sessionId in response");
        assert!(!session_id.is_empty());
        assert_eq!(body["machineId"], "owned-machine");
        assert_eq!(body["opaque"], true);

        // Control channel received exactly one notice with opaque: true and that id
        let notice = notices.try_recv().expect("must receive exactly one notice");
        assert_eq!(notice.session_id, session_id);
        assert!(notice.opaque);
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // The id minted this way is takeable as HalfKind::Opaque and NOT as a plain client half
        assert!(matches!(
            state.reserve_half(session_id, HalfKind::Client),
            Err(StatusCode::NOT_FOUND)
        ));
        assert!(state.reserve_half(session_id, HalfKind::Opaque).is_ok());

        server.abort();
    }

    #[tokio::test]
    async fn test_attach_session_rejects_other_accounts_machine() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("other-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(token)
            .json(&serde_json::json!({ "machineId": "other-machine" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "MACHINE_NOT_FOUND");

        // Nothing was pushed to the control channel
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        server.abort();
    }

    #[tokio::test]
    async fn test_attach_session_rejects_missing_or_invalid_bearer() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Missing bearer
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .json(&serde_json::json!({ "machineId": "owned-machine" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "UNAUTHORIZED");

        // Invalid bearer
        let response_invalid = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth("bad-token")
            .json(&serde_json::json!({ "machineId": "owned-machine" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response_invalid.status(), StatusCode::UNAUTHORIZED);
        let body_invalid: serde_json::Value = response_invalid.json().await.unwrap();
        assert_eq!(body_invalid["code"], "UNAUTHORIZED");

        // Nothing was pushed
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        server.abort();
    }

    #[tokio::test]
    async fn test_attach_session_rejects_offline_machine() {
        let state = test_state(vec![]);
        // Do NOT register a control channel for owned-machine (it is offline)
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(token)
            .json(&serde_json::json!({ "machineId": "owned-machine" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "MACHINE_OFFLINE");

        server.abort();
    }

    #[tokio::test]
    async fn test_attach_session_rejects_when_relay_is_not_account_origin() {
        let state = test_state(vec![]);
        let (base, server) = spawn_test_relay_with_account_state(state.clone(), None).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth("any-token")
            .json(&serde_json::json!({ "machineId": "some-machine" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn test_attach_session_resolves_aliased_machine_channel() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("token-alpha".into());
        state.bind_control_alias("token-alpha", "owned-machine".into());

        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(token)
            .json(&serde_json::json!({ "machineId": "owned-machine" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        let session_id = body["sessionId"].as_str().expect("sessionId in response");

        let notice = notices.try_recv().expect("must receive notice via alias");
        assert_eq!(notice.session_id, session_id);
        assert!(notice.opaque);

        server.abort();
    }

    #[tokio::test]
    async fn test_unregister_control_channel_interleaving_preserves_reconnected_grant_channel() {
        let state = test_state(vec![]);
        let (gen_1, _notices_1, _grants_1) =
            state.register_control_channel("reconnect-machine".into());

        // Concurrency interleaving regression test:
        // When unregister_control_channel drops `control_channels` before acquiring `grant_channels`,
        // a daemon reconnect can slip into that window, registering generation N+1.
        // The unregister loop then resumes and evicts the newly registered grant channel by name.
        //
        // Force the interleaving: hold `grant_channels` lock so the unregister task cannot proceed
        // past the gap between drop(control_channels) and grant_channels.lock().
        let mut grant_hold = state.inner.grant_channels.lock();

        let unregister_handle = {
            let state = state.clone();
            std::thread::spawn(move || {
                state.unregister_control_channel("reconnect-machine", gen_1);
            })
        };

        // If the defect is present (drop(channels) before grant_channels lock),
        // Thread A drops `control_channels`, allowing us to acquire it and observe
        // that "reconnect-machine" was removed from `control_channels` while Thread A
        // is suspended waiting for `grant_channels`.
        let mut defect_gap_detected = false;
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(30) {
            if let Some(mut controls) = state.inner.control_channels.try_lock() {
                if !controls.contains_key("reconnect-machine") {
                    defect_gap_detected = true;
                    // Reconnect occurs inside the gap: registers generation N+1 in both maps
                    let (tx2, _rx2) = tokio::sync::mpsc::channel(100);
                    let (gtx2, _grx2) = tokio::sync::mpsc::channel(1);
                    controls.insert(
                        "reconnect-machine".into(),
                        ControlChannel {
                            generation: gen_1 + 1,
                            tx: tx2,
                            capabilities: Arc::default(),
                        },
                    );
                    grant_hold.insert("reconnect-machine".into(), gtx2);
                    break;
                }
            }
            std::thread::yield_now();
        }

        // Release grant_channels so Thread A can proceed
        drop(grant_hold);
        unregister_handle
            .join()
            .expect("unregister thread panicked");

        if !defect_gap_detected {
            // Under the fix: control_channels was never dropped before grant_channels was acquired;
            // Thread A held both locks atomically so no gap existed. Simulate reconnect now:
            let (_gen_2, _notices_2, _grants_2) =
                state.register_control_channel("reconnect-machine".into());
        }

        // In the buggy code: Thread A woke up and removed "reconnect-machine" from grant_channels,
        // leaving the machine without a usable grant channel (404 NOT_FOUND).
        // In the fixed code: the machine still has a usable grant channel.
        let grant_present = state
            .inner
            .grant_channels
            .lock()
            .contains_key("reconnect-machine");
        assert!(
            grant_present,
            "reconnected grant channel must not be evicted by stale unregister"
        );
    }

    #[tokio::test]
    async fn test_unregister_control_channel_preserves_already_reconnected_grant_channel() {
        let state = test_state(vec![]);
        let (gen_1, _notices_1, _grants_1) =
            state.register_control_channel("already-reconnected".into());
        let (gen_2, _notices_2, _grants_2) =
            state.register_control_channel("already-reconnected".into());
        assert_eq!(gen_2, gen_1 + 1);

        state.unregister_control_channel("already-reconnected", gen_1);

        assert!(
            state
                .inner
                .grant_channels
                .lock()
                .contains_key("already-reconnected"),
            "grant channel for generation N+1 must survive unregister of generation N"
        );
    }

    #[tokio::test]
    async fn test_account_state_liveness_probe_lifecycle_and_channel_tracking() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );

        // Make owned-machine record stale in store
        let now = crate::account::store::now_secs();
        let stale_time =
            now.saturating_sub(crate::account::service::MACHINE_ONLINE_FRESHNESS_WINDOW_SECS + 300);
        account
            .mutate(|store| {
                if let Some(m) = store.machines.get_mut("rec-owned") {
                    m.last_seen_at = stale_time;
                }
                Ok(())
            })
            .expect("make machine stale");

        // 1. Before setting account state on relay: stale machine has no probe and is offline
        let rec = crate::account::service::enrolled_machine_by_id(&account, "owned-machine")
            .expect("find owned-machine");
        let view0 = account.machine_view(&rec, now);
        assert!(!view0.online, "stale machine without probe must be offline");

        // 2. Set account state on relay: installs liveness probe. Still offline because channel not registered yet.
        state.set_account_state(account.clone());
        let view1 = account.machine_view(&rec, now);
        assert!(!view1.online, "unregistered machine must remain offline");

        // Setting the same Arc again must retain the probe (ptr_eq guard)
        state.set_account_state(account.clone());
        let view1_repeat = account.machine_view(&rec, now);
        assert!(
            !view1_repeat.online,
            "probe must still be functional after setting same Arc"
        );

        // 3. Register live direct control channel: becomes online
        let (gen, rx, _grants) = state.register_control_channel("owned-machine".into());
        let view2 = account.machine_view(&rec, now);
        assert!(
            view2.online,
            "machine with live direct channel must be online"
        );

        // Repeat set_account_state with same Arc when channel is LIVE: probe must NOT be cleared
        state.set_account_state(account.clone());
        let view2_repeat = account.machine_view(&rec, now);
        assert!(
            view2_repeat.online,
            "probe must remain functional and online after re-setting same Arc with live channel"
        );

        // 4. Closed receiver: channel sender is closed, becomes offline
        drop(rx);
        let view3 = account.machine_view(&rec, now);
        assert!(
            !view3.online,
            "machine with closed channel receiver must report offline"
        );

        // 5. Register alias: machine registered under token-alpha, aliased to owned-machine -> online
        let (gen_alpha, _rx_alpha, _grants_alpha) =
            state.register_control_channel("token-alpha".into());
        state.bind_control_alias("token-alpha", "owned-machine".into());
        let view4 = account.machine_view(&rec, now);
        assert!(
            view4.online,
            "machine with live aliased channel must be online"
        );

        // 6. Generation unregister on token-alpha: removes channel and alias -> offline
        state.unregister_control_channel("token-alpha", gen_alpha);
        let view5 = account.machine_view(&rec, now);
        assert!(
            !view5.online,
            "unregistered alias channel must report offline"
        );

        // Clean up the dead gen 1 direct channel as well
        state.unregister_control_channel("owned-machine", gen);

        // 7. Re-register live channel, then test account replacement detaches old probe
        let (_gen_live, _rx_live, _grants_live) =
            state.register_control_channel("owned-machine".into());
        let view6_live = account.machine_view(&rec, now);
        assert!(
            view6_live.online,
            "re-registered live channel must report online"
        );

        let tmp2 = tempfile::tempdir().unwrap();
        let account2 = test_account_state(
            tmp2.path(),
            "user-2",
            "token-2",
            "owned-machine",
            "other-machine",
        );
        account2
            .mutate(|store| {
                if let Some(m) = store.machines.get_mut("rec-owned") {
                    m.last_seen_at = stale_time;
                }
                Ok(())
            })
            .expect("make machine stale in account2");
        state.set_account_state(account2.clone());

        // Old account must have its probe cleared by replacement and now report offline despite live channel
        let view_old_after_replace = account.machine_view(&rec, now);
        assert!(
            !view_old_after_replace.online,
            "old account must lose its probe on replacement and report offline despite live channel"
        );

        // New account received the probe and reports online for the live channel
        let rec2 = crate::account::service::enrolled_machine_by_id(&account2, "owned-machine")
            .expect("find owned-machine in account2");
        let view_new = account2.machine_view(&rec2, now);
        assert!(
            view_new.online,
            "new replacement account must receive probe and report online"
        );

        // 8. Test clear_account_state detaches probe from active account -> offline
        state.clear_account_state();
        let view7 = account2.machine_view(&rec2, now);
        assert!(
            !view7.online,
            "detached account must lose probe and report offline"
        );
    }

    /// Request line the relay's bearer probe uses before it consults account authorization.
    const DEVICE_PROBE_REQUEST_LINE: &str = "GET /api/v1/devices HTTP/1.1";

    /// Serves one machine-side tunnel session and returns the proxied request line with the
    /// paired data socket. Both waits are bounded, so the fixture can never hang.
    async fn next_machine_request(
        base: &str,
        notices: &mut mpsc::Receiver<IncomingSessionNotice>,
    ) -> (String, TestSocket) {
        let notice: IncomingSessionNotice = timeout(Duration::from_secs(5), notices.recv())
            .await
            .expect("timed out waiting for a machine session notice")
            .expect("control channel closed before a machine session notice arrived");
        assert!(!notice.opaque);
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .expect("machine data channel must connect");
        let frame = timeout(Duration::from_secs(5), data.next())
            .await
            .expect("timed out waiting for the proxied request")
            .expect("the data channel ended before the proxied request")
            .expect("the data channel failed before the proxied request");
        let raw = String::from_utf8(frame.into_data().to_vec()).expect("request bytes");
        let line = raw
            .lines()
            .next()
            .expect("the proxied request must carry a request line")
            .to_string();
        (line, data)
    }

    /// Answers a proxied HTTP request and asserts the relay releases the data half within 5s.
    /// The response carries `Connection: close` so the relay never parks the channel in its
    /// keep-alive pool; it drops that socket without a close handshake once it has parsed the
    /// response, so only boundedness is asserted here rather than the shape of that close.
    async fn reply_http(data: &mut TestSocket, status: StatusCode, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Unknown"),
            body.len()
        );
        data.send(TMessage::Binary(head.into_bytes().into()))
            .await
            .expect("send response head");
        if !body.is_empty() {
            data.send(TMessage::Binary(body.to_vec().into()))
                .await
                .expect("send response body");
        }
        let tail = timeout(Duration::from_secs(5), data.next()).await;
        assert!(
            tail.is_ok(),
            "the relay must release the data half within 5s of the response"
        );
    }

    /// Serves machine-side sessions until the spawned client request settles, classifying each
    /// proxied request by its request line: the relay's bearer probe
    /// ([`DEVICE_PROBE_REQUEST_LINE`]) is answered 401 so an account bearer falls through to
    /// account authorization, and any other request is asserted to be `forwarded_request_line`
    /// and answered with the scripted status/body.
    ///
    /// Terminating on the request itself - never on a sleep, a poll or a fixed session count -
    /// keeps the fixture deterministic on both paths: with the authorization gate intact the
    /// request settles right after the probe and no further session exists, while with the gate
    /// removed the forwarded request is still answered, so the caller's status assertion fails
    /// on the intended evidence instead of on a client timeout.
    async fn serve_machine_sessions_until<F>(
        base: &str,
        notices: &mut mpsc::Receiver<IncomingSessionNotice>,
        client_request: &mut F,
        forwarded_request_line: &str,
        forwarded_status: StatusCode,
        forwarded_body: &[u8],
    ) -> (usize, F::Output)
    where
        F: std::future::Future + Unpin,
    {
        let mut served = 0usize;
        loop {
            tokio::select! {
                settled = &mut *client_request => return (served, settled),
                session = next_machine_request(base, notices) => {
                    let (line, mut data) = session;
                    if line == DEVICE_PROBE_REQUEST_LINE {
                        reply_http(&mut data, StatusCode::UNAUTHORIZED, b"").await;
                    } else {
                        assert_eq!(
                            line, forwarded_request_line,
                            "unexpected request line on the machine side"
                        );
                        reply_http(&mut data, forwarded_status, forwarded_body).await;
                    }
                    served += 1;
                }
            }
        }
    }

    #[tokio::test]
    async fn host_proxy_rejects_foreign_account() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("other-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        // Spawned so the fixture below can stop the moment the request settles.
        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/other-machine/api/v1/health");
            async move { client.get(url).bearer_auth(token).send().await }
        });

        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(
            served, 0,
            "an account session bearer must never reach another account's machine, not even as a device probe"
        );
        let response = settled
            .expect("request task must not panic")
            .expect("host proxy request must return a response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "MACHINE_NOT_FOUND");

        server.abort();
    }

    #[tokio::test]
    async fn host_proxy_rejects_anonymous_on_account_relay() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        // 1. Missing Authorization header completely -> 401 UNAUTHORIZED, with no machine
        //    session at all: the gate rejects before it opens one.
        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/health");
            async move { client.get(url).send().await }
        });
        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(
            served, 0,
            "a request without a bearer must be rejected before any machine session"
        );
        let response = settled
            .expect("request task must not panic")
            .expect("anonymous host proxy request must return a response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "UNAUTHORIZED");

        // 2. Invalid/unknown bearer token (neither device token nor account session) -> 401
        //    UNAUTHORIZED. The bearer may only ever reach the machine as the device probe.
        let mut request_bad = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/health");
            async move { client.get(url).bearer_auth("bad-token").send().await }
        });
        let (served_bad, settled_bad) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request_bad,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(
            served_bad, 1,
            "an unknown bearer may only reach the device probe, never a forwarded request"
        );
        let response_bad = settled_bad
            .expect("request task must not panic")
            .expect("host proxy request must return a response");
        assert_eq!(response_bad.status(), StatusCode::UNAUTHORIZED);
        let body_bad: serde_json::Value = response_bad.json().await.unwrap();
        assert_eq!(body_bad["code"], "UNAUTHORIZED");

        server.abort();
    }

    #[tokio::test]
    async fn host_proxy_allows_owner() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let token = "valid-token";
        let account = test_account_state(
            tmp.path(),
            "user-1",
            token,
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/health");
            async move { client.get(url).bearer_auth(token).send().await }
        });

        // The owner path serves only the authorized forward (an account session is never used
        // as a device probe); the served count is deliberately not asserted here so a gate
        // mutation keeps the reject tests as the only RED evidence.
        let (_served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        let response = settled
            .expect("request task must not panic")
            .expect("host proxy request must return a response");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["status"], "healthy");

        server.abort();
    }

    #[tokio::test]
    async fn host_proxy_allows_authorized_device_token() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let device_token = "valid-paired-device-token";
        // Pre-register fresh cached device token in relay state (as happens after pair/exchange or authorize_device_token)
        state.register_device_token("owned-machine", device_token);

        let tmp = tempfile::tempdir().unwrap();
        // Account state has user-1, but no account session token matches the device token
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "user-session-token",
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        // A cached device token needs no probe: the forwarded request is the only session.
        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/health");
            async move { client.get(url).bearer_auth(device_token).send().await }
        });

        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy","paired":true}"#,
        )
        .await;
        assert_eq!(
            served, 1,
            "a cached device token must authorize without a device probe"
        );
        let response = settled
            .expect("request task must not panic")
            .expect("host proxy request must return a response");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["status"], "healthy");
        assert_eq!(body["paired"], true);

        server.abort();
    }

    #[tokio::test]
    async fn host_proxy_device_token_on_offline_machine_is_409_not_401() {
        // No control channel for owned-machine: the device-token check cannot reach the host.
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "user-session-token",
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let response = client
            .get(format!(
                "{http_base}/host/owned-machine/api/v1/capabilities"
            ))
            .bearer_auth("paired-device-token")
            .send()
            .await
            .unwrap();

        // An unconfirmed token is not a revoked one: a 401 here would make clients drop it.
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "MACHINE_OFFLINE");

        server.abort();
    }

    #[tokio::test]
    async fn host_proxy_device_token_check_failure_is_502_not_401() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let tmp = tempfile::tempdir().unwrap();
        let account = test_account_state(
            tmp.path(),
            "user-1",
            "user-session-token",
            "owned-machine",
            "other-machine",
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/capabilities");
            async move {
                client
                    .get(url)
                    .bearer_auth("paired-device-token")
                    .send()
                    .await
            }
        });

        // The host answers the device check with neither a grant nor a refusal.
        let (line, mut data) = next_machine_request(&base, &mut notices).await;
        assert_eq!(line, DEVICE_PROBE_REQUEST_LINE);
        reply_http(&mut data, StatusCode::INTERNAL_SERVER_ERROR, b"").await;

        let response = timeout(Duration::from_secs(5), request)
            .await
            .expect("host proxy request must settle")
            .expect("request task must not panic")
            .expect("host proxy request must return a response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "HOST_UNAVAILABLE");

        server.abort();
    }

    #[tokio::test]
    async fn stopped_owner_attach_session_is_402() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let token = "user-stopped-session-token";
        let user_id = "user-stopped-attach";
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "stopped-attach@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-owned".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-owned".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "owned-machine".into(),
                        display_name: "Owned Machine".into(),
                        public_key: "pubkey-1".into(),
                        attach_public_key: "attachkey-1".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                // More machines owned by the user create an active over_limit violation on Free
                // (FREE_HOSTS + 1 > FREE_HOSTS).
                store.machines.insert(
                    "rec-owned-2".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-owned-2".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "owned-machine-2".into(),
                        display_name: "Owned Machine 2".into(),
                        public_key: "pubkey-2".into(),
                        attach_public_key: "attachkey-2".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                seed_free_over_limit_fillers(store, user_id, now);
                store.billing_states.insert(
                    user_id.into(),
                    crate::account::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(now.saturating_sub(
                            crate::account::billing::entitlement::GRACE_SECS + 1000,
                        )),
                        stopped_at: Some(now.saturating_sub(100)),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Assert computed status before attach call is legitimately Stopped
        let eval_before =
            crate::account::billing::routes::entitlement_for_user(&account, user_id, now)
                .expect("entitlement evaluation");
        assert_eq!(
            eval_before.status,
            crate::account::billing::entitlement::EntitlementStatus::Stopped,
            "computed status before attach session must be Stopped"
        );
        assert!(
            !eval_before.remote_allowed,
            "remote access must not be allowed when stopped"
        );

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let attach_body = serde_json::json!({
            "machineId": "owned-machine"
        });

        let response = client
            .post(format!("{http_base}/api/v1/attach/session"))
            .bearer_auth(token)
            .json(&attach_body)
            .send()
            .await
            .expect("attach session request must respond");

        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "REMOTE_SUSPENDED");

        server.abort();
    }

    #[tokio::test]
    async fn stopped_owner_control_tunnel_refused() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let user_id = "user-stopped-control";
        let token = "user-stopped-ctrl-token";
        let identity = identity(101, "owned-stopped-ctrl");
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "stopped-ctrl@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-stopped-ctrl".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-stopped-ctrl".into(),
                        owner_user_id: user_id.into(),
                        machine_id: identity.machine_id.clone(),
                        display_name: identity.display_name.clone(),
                        public_key: identity.public_key.clone(),
                        attach_public_key: identity.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                // More machines owned by the user create an active over_limit violation on Free
                // (FREE_HOSTS + 1 > FREE_HOSTS).
                store.machines.insert(
                    "rec-stopped-ctrl-2".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-stopped-ctrl-2".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "stopped-ctrl-machine-2".into(),
                        display_name: "Stopped Ctrl Machine 2".into(),
                        public_key: "pubkey-ctrl-2".into(),
                        attach_public_key: "attachkey-ctrl-2".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                seed_free_over_limit_fillers(store, user_id, now);
                store.billing_states.insert(
                    user_id.into(),
                    crate::account::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(now.saturating_sub(
                            crate::account::billing::entitlement::GRACE_SECS + 1000,
                        )),
                        stopped_at: Some(now.saturating_sub(100)),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Assert computed status before control connection is legitimately Stopped
        let eval_before =
            crate::account::billing::routes::entitlement_for_user(&account, user_id, now)
                .expect("entitlement evaluation");
        assert_eq!(
            eval_before.status,
            crate::account::billing::entitlement::EntitlementStatus::Stopped,
            "computed status before control socket connect must be Stopped"
        );
        assert!(
            !eval_before.remote_allowed,
            "remote access must not be allowed when stopped"
        );

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

        let (mut socket, response) =
            authenticate_with_token(&base, &identity, false, false, None).await;

        assert!(
            !response.success,
            "control authentication must fail for a stopped account owner"
        );
        assert_eq!(response.error.as_deref(), Some("REMOTE_SUSPENDED"));

        let close_frame = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("server must close control socket within 5s")
            .expect("socket stream item must exist")
            .expect("socket read must not error");

        match close_frame {
            TMessage::Close(Some(frame)) => {
                assert_eq!(frame.reason.as_str(), "REMOTE_SUSPENDED");
                assert_eq!(u16::from(frame.code), 1008);
            }
            other => panic!("expected close frame with REMOTE_SUSPENDED reason, got {other:?}"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn static_token_machine_unaffected() {
        let state = test_state(vec!["test-machine-token".into()]);
        let (base, server) = spawn_test_relay_with_account_state(state.clone(), None).await;
        let identity = identity(102, "static-token-machine");

        let (_socket, response) =
            authenticate_with_token(&base, &identity, false, false, Some("test-machine-token"))
                .await;

        assert!(
            response.success,
            "static token machine must authenticate successfully without account billing gate"
        );
        assert!(response.error.is_none());

        server.abort();
    }

    #[tokio::test]
    async fn selfhost_never_checks() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let user_id = "user-selfhost";
        let token = "user-selfhost-token";
        let identity = identity(103, "selfhost-ctrl-machine");
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::SelfHost),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "selfhost@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-selfhost".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-selfhost".into(),
                        owner_user_id: user_id.into(),
                        machine_id: identity.machine_id.clone(),
                        display_name: identity.display_name.clone(),
                        public_key: identity.public_key.clone(),
                        attach_public_key: identity.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                // Mark stopped state in store; SelfHost must ignore it
                store.billing_states.insert(
                    user_id.into(),
                    crate::account::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(now - 700_000),
                        stopped_at: Some(now - 100),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

        let (_socket, response) =
            authenticate_with_token(&base, &identity, false, false, None).await;

        assert!(
            response.success,
            "selfhost relay must never refuse control socket on billing state"
        );
        assert!(response.error.is_none());

        server.abort();
    }

    #[tokio::test]
    async fn billing_evaluation_failure_refuses_control_tunnel() {
        let state = test_state(vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let user_id = "user-outage";
        let identity = identity(104, "outage-machine");
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "outage@example.com".into(),
                        created_at: now,
                    },
                );
                store.machines.insert(
                    "rec-outage".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-outage".into(),
                        owner_user_id: user_id.into(),
                        machine_id: identity.machine_id.clone(),
                        display_name: identity.display_name.clone(),
                        public_key: identity.public_key.clone(),
                        attach_public_key: identity.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;

        // Simulate billing store outage by corrupting the database file
        let db_path = tmp
            .path()
            .join("account")
            .join(crate::account::store::store_sqlite::STORE_SQLITE_FILENAME);
        assert!(
            db_path.exists(),
            "store database file must exist at {db_path:?} before corruption"
        );
        let wal_path = tmp.path().join("account").join(format!(
            "{}-wal",
            crate::account::store::store_sqlite::STORE_SQLITE_FILENAME
        ));
        if wal_path.exists() {
            let _ = std::fs::remove_file(&wal_path);
        }
        let shm_path = tmp.path().join("account").join(format!(
            "{}-shm",
            crate::account::store::store_sqlite::STORE_SQLITE_FILENAME
        ));
        if shm_path.exists() {
            let _ = std::fs::remove_file(&shm_path);
        }
        std::fs::write(&db_path, b"corrupted sqlite header garbage data").unwrap();

        let (_socket, response) =
            authenticate_with_token(&base, &identity, false, false, None).await;

        assert!(
            !response.success,
            "control authentication must fail when billing entitlement evaluation fails"
        );
        let err = response.error.expect("error message must be present");
        assert!(
            err.contains("ACCOUNT_ENTITLEMENT_UNAVAILABLE"),
            "error must indicate entitlement evaluation failure, got: {err}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn billing_store_error_refuses_a_device_token_proxy_with_503() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("store-error-machine".into());
        let device_token = "store-error-device-token";
        state.register_device_token("store-error-machine", device_token);

        let tmp = tempfile::tempdir().unwrap();
        let user_id = "user-store-error";
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "store-error@example.com".into(),
                        created_at: now,
                    },
                );
                store.machines.insert(
                    "rec-store-error".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-store-error".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "store-error-machine".into(),
                        display_name: "Store Error Machine".into(),
                        public_key: "pubkey-store-error".into(),
                        attach_public_key: "attachkey-store-error".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        // The account store becomes unreadable: the owner lookup fails instead of finding none.
        let store_dir = tmp.path().join("account");
        let db_path = store_dir.join(crate::account::store::store_sqlite::STORE_SQLITE_FILENAME);
        assert!(db_path.exists(), "store database must exist at {db_path:?}");
        for suffix in ["-wal", "-shm"] {
            let sidecar = store_dir.join(format!(
                "{}{suffix}",
                crate::account::store::store_sqlite::STORE_SQLITE_FILENAME
            ));
            if sidecar.exists() {
                std::fs::remove_file(&sidecar).unwrap();
            }
        }
        std::fs::write(&db_path, b"corrupted sqlite header garbage data").unwrap();

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/store-error-machine/api/v1/health");
            async move { client.get(url).bearer_auth(device_token).send().await }
        });
        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(
            served, 0,
            "an unreadable billing store must not pass as \"not enrolled\""
        );
        let response = settled
            .expect("request task must not panic")
            .expect("proxy request must return a response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "ACCOUNT_ENTITLEMENT_UNAVAILABLE");

        server.abort();
    }

    #[test]
    fn voice_routes_get_the_voice_body_bound() {
        // `path` is the `{*path}` wildcard after `/api/v1/`, so that is the form matched.
        for path in ["voice/transcribe", "voice/speak", "voice/status"] {
            assert!(voice_http_path(path), "{path}");
        }
        assert!(!voice_http_path("/api/v1/voice/transcribe"));
        assert!(!voice_http_path("voice/other"));
    }

    #[test]
    fn an_agent_control_wait_is_a_long_poll_with_or_without_its_query() {
        assert!(agent_control_wait_route(
            "/api/v1/agent-control/sessions/s1/wait?timeoutMs=60000"
        ));
        assert!(agent_control_wait_route(
            "/api/v1/agent-control/sessions/s1/wait"
        ));
        assert!(!agent_control_wait_route(
            "/api/v1/agent-control/sessions/s1"
        ));
        assert!(!agent_control_wait_route("/api/v1/worktree/status"));
    }

    #[tokio::test]
    async fn a_second_machine_on_a_shared_token_is_refused_instead_of_displacing_the_first() {
        let state = test_state(vec![]);
        let (first, _notices, _grants) = state.register_control_channel("shared-token".into());
        assert!(state.bind_control_alias("shared-token", "machine-a".into()));
        let admit = |announced: &'static str| {
            move |channels: &HashMap<String, ControlChannel>| {
                !token_held_by_another_machine(channels, "shared-token", Some(announced))
            }
        };

        let refused = state.register_control_channel_if(
            "shared-token".into(),
            Arc::default(),
            admit("machine-b"),
        );
        assert!(refused.is_none());
        assert_eq!(
            state.inner.control_channels.lock()["shared-token"].generation,
            first,
            "the live holder keeps its registration"
        );

        // The same machine reconnecting (its old socket half-open) still replaces itself.
        let reconnect = state.register_control_channel_if(
            "shared-token".into(),
            Arc::default(),
            admit("machine-a"),
        );
        assert!(reconnect.is_some_and(|(generation, ..)| generation != first));
    }

    #[tokio::test]
    async fn one_machine_cannot_take_every_socket_ticket() {
        let state = test_state(vec![]);
        let (_generation, _notices, _grants) =
            state.register_control_channel("browser-machine".into());
        for _ in 0..MAX_SOCKET_TICKETS_PER_MACHINE {
            issue_test_ticket(&state, "/api/v1/events").await;
        }
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-device-token".parse().unwrap());
        let response = socket_ticket_handler(
            State(state.clone()),
            AxumPath("browser-machine".into()),
            None,
            headers,
            Json(serde_json::json!({"target": "/api/v1/events"})),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(response.into_body(), MAX_MESSAGE_SIZE)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["code"], "RELAY_BUSY");
        assert_eq!(
            state.inner.pending_socket_tickets.lock().len(),
            MAX_SOCKET_TICKETS_PER_MACHINE
        );
    }

    #[tokio::test]
    async fn stopped_owner_device_token_proxy_refused() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("owned-machine".into());
        let device_token = "valid-stopped-device-token";
        state.register_device_token("owned-machine", device_token);

        let tmp = tempfile::tempdir().unwrap();
        let user_id = "user-stopped-dev";
        let session_token = "user-session-token";
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let account = Arc::new(
            crate::account::service::AccountState::new(
                tmp.path().join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        );
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: "stopped-dev@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(session_token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-owned".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-owned".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "owned-machine".into(),
                        display_name: "Owned Machine".into(),
                        public_key: "pubkey-1".into(),
                        attach_public_key: "attachkey-1".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                // More machines create an active over_limit violation on Free (FREE_HOSTS + 1 > FREE_HOSTS).
                store.machines.insert(
                    "rec-owned-2".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-owned-2".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "owned-machine-2".into(),
                        display_name: "Owned Machine 2".into(),
                        public_key: "pubkey-2".into(),
                        attach_public_key: "attachkey-2".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                seed_free_over_limit_fillers(store, user_id, now);
                store.billing_states.insert(
                    user_id.into(),
                    crate::account::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(now.saturating_sub(
                            crate::account::billing::entitlement::GRACE_SECS + 1000,
                        )),
                        stopped_at: Some(now.saturating_sub(100)),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Assert computed status before proxy call is legitimately Stopped
        let eval_before =
            crate::account::billing::routes::entitlement_for_user(&account, user_id, now)
                .expect("entitlement evaluation");
        assert_eq!(
            eval_before.status,
            crate::account::billing::entitlement::EntitlementStatus::Stopped,
            "computed status before proxy request must be Stopped"
        );
        assert!(
            !eval_before.remote_allowed,
            "remote access must not be allowed when stopped"
        );

        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account)).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/owned-machine/api/v1/health");
            async move { client.get(url).bearer_auth(device_token).send().await }
        });

        // The request must be rejected by the relay gate before reaching the machine
        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy"}"#,
        )
        .await;
        assert_eq!(
            served, 0,
            "a valid device token for a stopped account must be rejected before opening any machine session"
        );
        let response = settled
            .expect("request task must not panic")
            .expect("proxy request must return a response");
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["code"], "REMOTE_SUSPENDED");
        let details = body.get("details").expect("details must be present");
        assert_eq!(details["status"], "stopped");
        assert_eq!(details["plan"], "free");
        assert_eq!(details["stoppedAt"], now.saturating_sub(100));

        server.abort();
    }

    #[tokio::test]
    async fn static_token_device_token_proxy_unaffected() {
        let state = test_state(vec![]);
        let (_generation, mut notices, _grants) =
            state.register_control_channel("static-machine".into());
        let device_token = "valid-static-device-token";
        state.register_device_token("static-machine", device_token);

        // Standalone relay without account state
        let (base, server) = spawn_test_relay_with_account_state(state.clone(), None).await;
        let http_base = base.replace("ws://", "http://");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let mut request = tokio::spawn({
            let client = client.clone();
            let url = format!("{http_base}/host/static-machine/api/v1/health");
            async move { client.get(url).bearer_auth(device_token).send().await }
        });

        let (served, settled) = serve_machine_sessions_until(
            &base,
            &mut notices,
            &mut request,
            "GET /api/v1/health HTTP/1.1",
            StatusCode::OK,
            br#"{"status":"healthy","static":true}"#,
        )
        .await;
        assert_eq!(
            served, 1,
            "a cached device token for a static machine must authorize without account checks"
        );
        let response = settled
            .expect("request task must not panic")
            .expect("proxy request must return a response");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["status"], "healthy");
        assert_eq!(body["static"], true);

        server.abort();
    }

    /// A commercial account state whose store backs the suspension tests.
    fn test_suspension_account(
        temp_dir: &std::path::Path,
    ) -> Arc<crate::account::service::AccountState> {
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            temp_dir.join("mail"),
        ));
        Arc::new(
            crate::account::service::AccountState::new(
                temp_dir.join("account"),
                "https://relay.test",
                mailer,
            )
            .with_deployment_mode(crate::account::origin::DeploymentMode::Commercial),
        )
    }

    /// Seeds `FREE_HOSTS - 1` extra machines for `user_id`. Added to a fixture that already
    /// holds two machines, the owner is one machine over the Free limit.
    fn seed_free_over_limit_fillers(
        store: &mut crate::account::store::AccountStore,
        user_id: &str,
        now: u64,
    ) {
        for index in 0..crate::account::billing::entitlement::FREE_HOSTS - 1 {
            let id = format!("filler-{user_id}-{index}");
            store.machines.insert(
                format!("rec-{id}"),
                crate::account::store::MachineRecord {
                    machine_record_id: format!("rec-{id}"),
                    owner_user_id: user_id.into(),
                    machine_id: id.clone(),
                    display_name: id.clone(),
                    public_key: format!("pubkey-{id}"),
                    attach_public_key: format!("attachkey-{id}"),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
        }
    }

    /// Enrolls `machine_count` machines for `user_id` — the first carrying `public_key` and
    /// `machine_id` — and seeds the owner's grace start when one is given.
    ///
    /// `FREE_HOSTS + 1` machines on the Free plan are over its limit, so an owner seeded with a
    /// grace start is a real violation rather than a hypothetical one.
    fn seed_suspension_owner(
        account: &Arc<crate::account::service::AccountState>,
        user_id: &str,
        session_token: &str,
        machine_id: &str,
        machine_public_key: &str,
        grace_started_at: Option<u64>,
        machine_count: usize,
    ) {
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    crate::account::store::UserRecord {
                        user_id: user_id.into(),
                        email: format!("{user_id}@example.com"),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    crate::account::store::token_hash(session_token),
                    crate::account::store::SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                for index in 0..machine_count {
                    let id = if index == 0 {
                        machine_id.to_string()
                    } else {
                        format!("{machine_id}-{index}")
                    };
                    let public_key = if index == 0 {
                        machine_public_key.to_string()
                    } else {
                        format!("pubkey-{id}")
                    };
                    store.machines.insert(
                        format!("rec-{id}"),
                        crate::account::store::MachineRecord {
                            machine_record_id: format!("rec-{id}"),
                            owner_user_id: user_id.into(),
                            machine_id: id.clone(),
                            display_name: id.clone(),
                            public_key,
                            attach_public_key: format!("attachkey-{id}"),
                            relay_origin: "https://relay.test".into(),
                            platform: "linux".into(),
                            enrollment_epoch: 1,
                            enrolled_at: now,
                            last_seen_at: now,
                            device_key: None,
                        },
                    );
                }
                if let Some(grace_started_at) = grace_started_at {
                    store.billing_states.insert(
                        user_id.into(),
                        crate::account::store::BillingStateRecord {
                            owner_key: user_id.into(),
                            grace_started_at: Some(grace_started_at),
                            stopped_at: None,
                            last_notice: None,
                        },
                    );
                }
                Ok(())
            })
            .expect("seed the suspension fixture");
    }

    /// Authenticates a control tunnel, allocates a session and pairs both halves, proving the
    /// splice is live before the test makes the assertion it actually cares about.
    ///
    /// The daemon half connects first, so it owns the splice and the browser half is the peer.
    async fn open_live_session(
        base: &str,
        identity: &crate::remote::auth::MachineIdentity,
    ) -> (TestSocket, TestSocket, TestSocket, IncomingSessionNotice) {
        let (mut control, response) =
            authenticate_with_token(base, identity, false, false, None).await;
        assert!(
            response.success,
            "the control tunnel must authenticate: {:?}",
            response.error
        );
        let notice = allocate(&mut control).await;
        let (mut data, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{}", notice.session_id))
                .await
                .unwrap();
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("{base}/tunnel/client/{}", notice.session_id))
                .await
                .unwrap();
        client.send(TMessage::Text("live".into())).await.unwrap();
        let frame = timeout(Duration::from_secs(5), data.next())
            .await
            .expect("the paired halves must forward a frame")
            .expect("the daemon half must stay open")
            .expect("the frame read must not error");
        assert_eq!(frame.to_text().unwrap(), "live");
        (control, client, data, notice)
    }

    #[tokio::test]
    async fn a_suspended_owner_is_refused_before_the_host_mints_a_device() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(vec![]);
        let machine_id = "suspended-pair-machine";
        let now = crate::account::store::now_secs();
        let account = test_suspension_account(tmp.path());
        seed_suspension_owner(
            &account,
            "user-suspended-pair",
            "user-suspended-pair-token",
            machine_id,
            &identity(202, machine_id).public_key,
            Some(now.saturating_sub(crate::account::billing::entitlement::GRACE_SECS + 1000)),
            crate::account::billing::entitlement::FREE_HOSTS as usize + 1,
        );
        let entitlement = crate::account::billing::routes::entitlement_for_user(
            &account,
            "user-suspended-pair",
            crate::account::billing::routes::billing_now(),
        )
        .unwrap();
        assert!(
            !entitlement.remote_allowed,
            "the fixture owner must be stopped"
        );
        state.set_account_state(account);
        let (generation, mut notices, _grants) = state.register_control_channel(machine_id.into());
        state
            .register_pairing(machine_id, generation, security_registration(machine_id))
            .unwrap();
        assert_eq!(
            security_claim(&state, "123456").await,
            StatusCode::PAYMENT_REQUIRED
        );
        // The exchange never reached the host: no data channel was requested.
        assert!(matches!(
            notices.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(
            state.inner.pairings.lock()["123456"].state,
            PairingState::Ready
        );
    }

    #[test]
    fn one_unreadable_machine_or_owner_does_not_abort_the_suspension_sweep() {
        let candidates: Vec<String> = ["broken-machine", "stopped-machine", "broken-owner-machine"]
            .into_iter()
            .map(String::from)
            .collect();
        let targets = suspension_targets_with(
            &candidates,
            |machine| match machine {
                "broken-machine" => Err(crate::account::service::ApiError::internal("corrupt row")),
                "stopped-machine" => Ok(Some((machine.into(), "stopped-owner".into()))),
                _ => Ok(Some((machine.into(), "broken-owner".into()))),
            },
            |owner| match owner {
                "stopped-owner" => Ok(true),
                _ => Err(crate::account::service::ApiError::internal(
                    "unreadable billing",
                )),
            },
        );
        assert_eq!(targets.owners, HashSet::from(["stopped-owner".to_string()]));
        assert_eq!(
            targets.machines,
            HashSet::from(["stopped-machine".to_string()])
        );
    }

    #[tokio::test]
    async fn suspension_closes_live_sessions_with_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(vec![]);
        let user_id = "user-suspension";
        let machine_id = "suspension-machine";
        let identity = identity(201, machine_id);
        let now = crate::account::store::now_secs();
        let account = test_suspension_account(tmp.path());
        // Grace starts now, so the tunnel below is admitted at the real clock and only the
        // injected clock is past the deadline: the same store, a later decision.
        seed_suspension_owner(
            &account,
            user_id,
            "user-suspension-token",
            machine_id,
            &identity.public_key,
            Some(now),
            crate::account::billing::entitlement::FREE_HOSTS as usize + 1,
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;

        let (mut control, mut client, _data, _notice) = open_live_session(&base, &identity).await;

        let virtual_now = now + crate::account::billing::entitlement::GRACE_SECS;
        let sweep = state
            .sweep_suspended_owners(virtual_now)
            .await
            .expect("the sweep must evaluate the store");
        assert_eq!(
            sweep.stopped_owners, 1,
            "the injected clock is past the grace deadline"
        );
        assert_eq!(sweep.closed_sessions, 1);
        assert_eq!(sweep.closed_controls, 1);

        // Prearmed and bounded: the browser half must be told exactly why, and the daemon's
        // control tunnel must end for the same reason instead of lingering.
        let browser_close = timeout(Duration::from_secs(5), client.next())
            .await
            .expect("the browser half must close")
            .expect("the browser half must yield a frame")
            .expect("the browser half must not error");
        match browser_close {
            TMessage::Close(Some(frame)) => {
                assert_eq!(frame.reason.as_str(), "REMOTE_SUSPENDED");
                assert_eq!(u16::from(frame.code), 1008);
            }
            other => panic!("expected REMOTE_SUSPENDED on the browser half, got {other:?}"),
        }
        let control_close = timeout(Duration::from_secs(5), control.next())
            .await
            .expect("the control tunnel must close")
            .expect("the control tunnel must yield a frame")
            .expect("the control tunnel must not error");
        match control_close {
            TMessage::Close(Some(frame)) => assert_eq!(frame.reason.as_str(), "REMOTE_SUSPENDED"),
            other => panic!("expected REMOTE_SUSPENDED on the control tunnel, got {other:?}"),
        }

        // A stop is a state flag: the machine record and the account survive it.
        assert!(
            crate::account::service::owner_stopped_at(&account, user_id).is_some(),
            "the stop must be persisted through the billing store"
        );
        assert!(
            crate::account::service::try_enrolled_machine_by_id(&account, machine_id)
                .expect("store read")
                .is_some(),
            "the machine record must survive the stop"
        );

        server.abort();
    }

    #[tokio::test]
    async fn suspension_skips_healthy_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(vec![]);
        let account = test_suspension_account(tmp.path());
        let now = crate::account::store::now_secs();
        let stopped_id = "stopped-owner-machine";
        let stopped_identity = identity(202, stopped_id);
        seed_suspension_owner(
            &account,
            "user-stopped-owner",
            "stopped-owner-token",
            stopped_id,
            &stopped_identity.public_key,
            Some(now),
            crate::account::billing::entitlement::FREE_HOSTS as usize + 1,
        );
        let healthy_id = "healthy-owner-machine";
        let healthy_identity = identity(203, healthy_id);
        seed_suspension_owner(
            &account,
            "user-healthy-owner",
            "healthy-owner-token",
            healthy_id,
            &healthy_identity.public_key,
            None,
            1,
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;

        let (mut stopped_control, mut stopped_client, _stopped_data, _) =
            open_live_session(&base, &stopped_identity).await;
        let (mut healthy_control, mut healthy_client, mut healthy_data, _) =
            open_live_session(&base, &healthy_identity).await;

        let virtual_now = now + crate::account::billing::entitlement::GRACE_SECS;
        let sweep = state
            .sweep_suspended_owners(virtual_now)
            .await
            .expect("the sweep must evaluate the store");
        assert_eq!(
            sweep.stopped_owners, 1,
            "only the owner past the deadline is stopped"
        );
        assert_eq!(
            sweep.closed_sessions, 1,
            "the healthy owner's session must survive the pass"
        );
        assert_eq!(sweep.closed_controls, 1);

        let stopped_close = timeout(Duration::from_secs(5), stopped_client.next())
            .await
            .expect("the stopped owner's browser half must close")
            .expect("the stopped owner's browser half must yield a frame")
            .expect("the stopped owner's browser half must not error");
        match stopped_close {
            TMessage::Close(Some(frame)) => assert_eq!(frame.reason.as_str(), "REMOTE_SUSPENDED"),
            other => panic!("expected REMOTE_SUSPENDED on the stopped owner, got {other:?}"),
        }
        let stopped_control_close = timeout(Duration::from_secs(5), stopped_control.next())
            .await
            .expect("the stopped owner's control tunnel must close")
            .expect("the stopped owner's control tunnel must yield a frame")
            .expect("the stopped owner's control tunnel must not error");
        assert!(matches!(stopped_control_close, TMessage::Close(Some(_))));

        // The healthy owner keeps working: a frame still crosses the live splice and the
        // control tunnel still allocates a session.
        healthy_client
            .send(TMessage::Text("still-live".into()))
            .await
            .unwrap();
        let frame = timeout(Duration::from_secs(5), healthy_data.next())
            .await
            .expect("the healthy session must still forward frames")
            .expect("the healthy daemon half must stay open")
            .expect("the healthy frame read must not error");
        assert_eq!(frame.to_text().unwrap(), "still-live");
        let notice = allocate(&mut healthy_control).await;
        assert!(!notice.session_id.is_empty());

        assert!(
            crate::account::service::owner_stopped_at(&account, "user-healthy-owner").is_none(),
            "a healthy owner must not be marked stopped"
        );
        assert!(
            crate::account::service::owner_stopped_at(&account, "user-stopped-owner").is_some(),
            "the stopped owner must be marked stopped"
        );

        server.abort();
    }

    #[tokio::test]
    async fn resolved_owner_reconnects() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(vec![]);
        let user_id = "user-resolved";
        let machine_id = "resolved-machine";
        let identity = identity(204, machine_id);
        let now = crate::account::store::now_secs();
        let account = test_suspension_account(tmp.path());
        // The violation starts now, so the tunnel and session below are admitted while the
        // owner is still inside the grace window.
        seed_suspension_owner(
            &account,
            user_id,
            "user-resolved-token",
            machine_id,
            &identity.public_key,
            Some(now),
            crate::account::billing::entitlement::FREE_HOSTS as usize + 1,
        );
        let (base, server) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;

        let (mut control, mut client, _data, _notice) = open_live_session(&base, &identity).await;

        // Record that the deadline has passed — the same store change the passage of time
        // makes in production — while the tunnel and the session stay live.
        account
            .mutate(|store| {
                store.billing_states.insert(
                    user_id.into(),
                    crate::account::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(
                            now.saturating_sub(
                                crate::account::billing::entitlement::GRACE_SECS + 30,
                            ),
                        ),
                        stopped_at: None,
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .expect("record the end of the grace period");

        // The admission gate already refuses a new tunnel for the stopped owner...
        let (_refused, response) =
            authenticate_with_token(&base, &identity, false, false, None).await;
        assert!(
            !response.success,
            "a stopped owner must not open a control tunnel"
        );
        assert_eq!(response.error.as_deref(), Some("REMOTE_SUSPENDED"));

        // ...and the sweeper ends the tunnel and the session that predate the stop.
        let sweep = state
            .sweep_suspended_owners(now)
            .await
            .expect("the sweep must evaluate the store");
        assert_eq!(
            sweep.stopped_owners, 1,
            "the real clock is past the grace deadline"
        );
        assert_eq!(sweep.closed_sessions, 1);
        assert_eq!(sweep.closed_controls, 1);
        let browser_close = timeout(Duration::from_secs(5), client.next())
            .await
            .expect("the browser half must close")
            .expect("the browser half must yield a frame")
            .expect("the browser half must not error");
        match browser_close {
            TMessage::Close(Some(frame)) => assert_eq!(frame.reason.as_str(), "REMOTE_SUSPENDED"),
            other => panic!("expected REMOTE_SUSPENDED on the browser half, got {other:?}"),
        }
        assert!(matches!(
            timeout(Duration::from_secs(5), control.next())
                .await
                .expect("the control tunnel must close")
                .expect("the control tunnel must yield a frame")
                .expect("the control tunnel must not error"),
            TMessage::Close(Some(_))
        ));
        assert!(
            crate::account::service::owner_stopped_at(&account, user_id).is_some(),
            "the sweep persists the stop through the billing store"
        );

        // Resolution: the owner upgrades to Pro, so every machine fits the plan limit.
        account
            .mutate(|store| {
                store.subscriptions.insert(
                    "sub-resolved".into(),
                    crate::account::store::SubscriptionRecord {
                        subscription_id: "sub-resolved".into(),
                        owner_user_id: user_id.into(),
                        org_id: None,
                        plan_key: "pro_monthly".into(),
                        seats: 0,
                        host_packs: 0,
                        kind: crate::account::billing::routes::KIND_BASE.into(),
                        status: "active".into(),
                        ends_at: None,
                        ls_customer_id: Some("cust-resolved".into()),
                        ls_updated_at: now,
                        manage_url: None,
                    },
                );
                Ok(())
            })
            .expect("record the upgrade");

        // The owner reconnects: admission and a fresh live session both work again.
        let (_control, _client, _data, notice) = open_live_session(&base, &identity).await;
        assert!(!notice.session_id.is_empty());
        let sweep = state
            .sweep_suspended_owners(now)
            .await
            .expect("the sweep must evaluate the store");
        assert_eq!(sweep.stopped_owners, 0, "a resolved owner is not stopped");
        assert_eq!(sweep.closed_sessions, 0);
        assert!(
            crate::account::service::owner_stopped_at(&account, user_id).is_none(),
            "resolution clears the persisted stop"
        );

        server.abort();
    }

    #[tokio::test]
    async fn suspension_sweeper_ends_a_session_on_its_own_tick() {
        // Virtual time: the sweeper's own interval fires without a wall-clock sleep.
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(vec![]);
        let machine_id = "sweeper-tick-machine";
        let identity = identity(205, machine_id);
        let now = crate::account::store::now_secs();
        let account = test_suspension_account(tmp.path());
        seed_suspension_owner(
            &account,
            "user-sweeper-tick",
            "sweeper-tick-token",
            machine_id,
            &identity.public_key,
            Some(now.saturating_sub(crate::account::billing::entitlement::GRACE_SECS + 30)),
            crate::account::billing::entitlement::FREE_HOSTS as usize + 1,
        );
        state.set_account_state(account);

        let (generation, _notices, _grants) =
            state.register_control_channel(machine_id.to_string());
        let session_id = "sweeper-tick-session";
        assert!(
            state.issue_session(machine_id, session_id, Some(generation), false),
            "the control channel must accept a session"
        );
        let mut suspension = state.session_suspension_receiver(session_id);

        tokio::time::pause();
        let sweeper =
            spawn_suspension_sweeper_with_interval(state.clone(), SUSPENSION_SWEEP_INTERVAL);
        // Let the spawned task register its sleep with the timer wheel before time moves.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(SUSPENSION_SWEEP_INTERVAL).await;
        tokio::time::resume();

        let reason = timeout(
            Duration::from_secs(5),
            next_suspension_reason(&mut suspension),
        )
        .await
        .expect("the sweeper must end the session on its own interval");
        assert_eq!(reason, "REMOTE_SUSPENDED");
        sweeper.abort();
    }

    #[tokio::test]
    async fn authenticated_control_socket_client_initiated_close_handshake() {
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let state = test_state(vec![]);
        let (base, relay) = spawn_test_relay_with_state(state.clone()).await;
        let machine_id = "close-handshake-machine";
        let machine_ident = identity(206, machine_id);

        let (mut control, auth) = authenticate(&base, &machine_ident, false, false).await;
        assert!(
            auth.success,
            "control channel must authenticate successfully"
        );

        let close_frame = CloseFrame {
            code: CloseCode::Normal,
            reason: "probe clean close".into(),
        };
        control
            .send(TMessage::Close(Some(close_frame)))
            .await
            .expect("send client close frame");

        let mut observed_close = None;
        let read_close = async {
            while let Some(msg) = control.next().await {
                match msg {
                    Ok(TMessage::Close(frame)) => {
                        observed_close = frame;
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => panic!("unexpected error waiting for close handshake: {error}"),
                }
            }
        };
        timeout(Duration::from_secs(5), read_close)
            .await
            .expect("server must complete the WebSocket close handshake within timeout");

        let frame = observed_close.expect("server must return an echoed close frame");
        assert_eq!(frame.code, CloseCode::Normal);
        assert_eq!(frame.reason.as_str(), "probe clean close");

        relay.abort();
    }

    const LEASE_T0: u64 = 1_000_000;
    const LEASE_USER: &str = "user-1";

    /// Enrolls a second machine of `user-1` next to the fixture's `owned-machine`.
    fn add_second_machine(account: &crate::account::service::AccountState) {
        let now = crate::account::store::now_secs();
        account
            .mutate(|store| {
                store.machines.insert(
                    "rec-second".into(),
                    crate::account::store::MachineRecord {
                        machine_record_id: "rec-second".into(),
                        owner_user_id: LEASE_USER.into(),
                        machine_id: "second-machine".into(),
                        display_name: "Second Machine".into(),
                        public_key: "pubkey-3".into(),
                        attach_public_key: "attachkey-3".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .expect("enroll second machine");
    }

    /// A relay with account state: `owned-machine` and `second-machine` belong to `user-1`,
    /// `other-machine` to another account. Each control key is bound as an authenticated
    /// socket would bind it.
    fn lease_relay(
        tmp: &std::path::Path,
    ) -> (RelayState, Arc<crate::account::service::AccountState>) {
        let account = test_account_state(
            tmp,
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        add_second_machine(&account);
        let state = test_state(vec![]);
        state.set_account_state(account.clone());
        // Tests run on the synthetic `LEASE_T0` clock, long after this relay's real start: no
        // startup quarantine unless a test simulates a restart with `restart_relay_at`.
        state
            .inner
            .lease_quarantine_until
            .store(0, Ordering::Relaxed);
        {
            let mut keys = state.inner.machine_public_keys.lock();
            keys.insert("owned-machine".into(), "pubkey-1".into());
            keys.insert("other-machine".into(), "pubkey-2".into());
            keys.insert("second-machine".into(), "pubkey-3".into());
        }
        (state, account)
    }

    /// How the answer to a lease release goes missing.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum ReleaseFault {
        /// The relay recorded it; the answer is lost.
        AnswerLost,
        /// Nothing arrives and the call does not end.
        Unanswered,
    }

    /// One machine's control session with a real relay over a real account store.
    pub(crate) struct RelayMachine {
        state: RelayState,
        pub(crate) machine: &'static str,
        /// How far the relay's clock is ahead of the real one for this machine's requests.
        pub(crate) ahead: std::sync::atomic::AtomicU64,
        /// The relay records the next report that this machine hosts this bot, and its answer is
        /// lost. Other reports are answered: the machine sends them whenever it likes.
        pub(crate) lose_report_answer: Mutex<Option<String>>,
        /// While set, no request reaches the relay.
        pub(crate) down: std::sync::atomic::AtomicBool,
        pub(crate) release_fault: Mutex<Option<ReleaseFault>>,
        /// Every lease release the relay answered.
        pub(crate) released: Mutex<Vec<SupervisorLeaseRelease>>,
        /// What the machine told the relay it hosts, each sent once the relay recorded it.
        hosting: tokio::sync::watch::Sender<Vec<String>>,
        capability: tokio::sync::watch::Sender<Option<bool>>,
    }

    impl RelayMachine {
        /// Two machines of one account on one relay.
        pub(crate) fn pair(tmp: &std::path::Path) -> [Arc<Self>; 2] {
            let (state, _account) = lease_relay(tmp);
            ["owned-machine", "second-machine"].map(|machine| {
                Arc::new(Self {
                    state: state.clone(),
                    machine,
                    ahead: Default::default(),
                    lose_report_answer: Default::default(),
                    down: Default::default(),
                    release_fault: Default::default(),
                    released: Default::default(),
                    hosting: tokio::sync::watch::channel(Vec::new()).0,
                    capability: tokio::sync::watch::channel(Some(true)).0,
                })
            })
        }

        pub(crate) fn hosting(&self) -> tokio::sync::watch::Receiver<Vec<String>> {
            self.hosting.subscribe()
        }

        /// Closes this machine's relay session, or opens one.
        pub(crate) fn connect(&self, connected: bool) {
            self.down.store(!connected, Ordering::SeqCst);
            self.capability.send_replace(connected.then_some(true));
        }

        fn now(&self) -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + self.ahead.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::daemon::supervisor_lease_client::LeaseTransport for RelayMachine {
        fn subscribe_capability(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
            self.capability.subscribe()
        }

        fn bots_capable(&self) -> bool {
            true
        }

        async fn call(
            &self,
            request: SupervisorLeaseRequest,
        ) -> Result<SupervisorLeaseAck, crate::remote::relay_client::LeaseCallError> {
            if self.down.load(Ordering::SeqCst) {
                return Err(crate::remote::relay_client::LeaseCallError::NotConnected);
            }
            let fault = matches!(request, SupervisorLeaseRequest::SupervisorLeaseRelease(_))
                .then(|| *self.release_fault.lock())
                .flatten();
            if fault == Some(ReleaseFault::Unanswered) {
                std::future::pending::<()>().await;
            }
            let ack = self
                .state
                .answer_supervisor_lease(self.machine, &request, self.now());
            if let SupervisorLeaseRequest::SupervisorLeaseRelease(release) = request {
                self.released.lock().push(release);
            }
            if fault == Some(ReleaseFault::AnswerLost) {
                return Err(crate::remote::relay_client::LeaseCallError::Timeout);
            }
            Ok(ack)
        }

        async fn bot_call(
            &self,
            request: SupervisorBotRequest,
        ) -> Result<SupervisorBotAck, crate::remote::relay_client::LeaseCallError> {
            if self.down.load(Ordering::SeqCst) {
                return Err(crate::remote::relay_client::LeaseCallError::NotConnected);
            }
            let ack = self
                .state
                .answer_supervisor_bot(self.machine, &request, self.now());
            if let SupervisorBotRequest::SupervisorBotList(list) = request {
                if let Some(hosting) = list.hosting {
                    let lost = self
                        .lose_report_answer
                        .lock()
                        .take_if(|bot| *bot == hosting)
                        .is_some();
                    self.hosting.send_modify(|sent| sent.push(hosting));
                    if lost {
                        return Err(crate::remote::relay_client::LeaseCallError::Timeout);
                    }
                }
            }
            Ok(ack)
        }
    }

    fn acquire_req(checkpoint: Option<&str>, force: bool) -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
            request_id: "acquire".into(),
            supervisor_id: None,
            checkpoint_id: checkpoint.map(str::to_string),
            force,
        })
    }

    fn renew_req(fence: u64) -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseRenew(SupervisorLeaseRenew {
            request_id: "renew".into(),
            supervisor_id: None,
            fence,
            checkpoint_id: None,
        })
    }

    fn release_req(
        fence: u64,
        checkpoint: Option<&str>,
        reserved_for: Option<&str>,
    ) -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
            request_id: "release".into(),
            supervisor_id: None,
            fence,
            checkpoint_id: checkpoint.map(str::to_string),
            reserved_for: reserved_for.map(str::to_string),
        })
    }

    fn query_req() -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
            request_id: "query".into(),
            supervisor_id: None,
            no_holder_reported: false,
        })
    }

    fn lease_row(
        account: &crate::account::service::AccountState,
        user_id: &str,
    ) -> Option<SupervisorLeaseRecord> {
        lease::current_in(&account.data_dir, user_id, lease::DEFAULT_SUPERVISOR_ID)
            .expect("read lease row")
    }

    fn set_standby(account: &crate::account::service::AccountState, on: bool) {
        let marker = account
            .data_dir
            .join(crate::account::store::store_sqlite::STANDBY_MARKER_FILENAME);
        if on {
            std::fs::write(marker, b"").expect("write standby marker");
        } else {
            std::fs::remove_file(marker).expect("remove standby marker");
        }
    }

    /// Simulates a relay process start at `started_at` on the lease clock.
    fn restart_relay_at(state: &RelayState, started_at: u64) {
        state
            .inner
            .lease_quarantine_until
            .store(lease_quarantine_end(started_at), Ordering::Relaxed);
    }

    #[test]
    fn supervisor_lease_frames_parse_as_control_requests_and_old_frames_still_do() {
        assert!(matches!(
            serde_json::from_str::<ControlRequest>(r#"{"type":"AllocateSession"}"#),
            Ok(ControlRequest::AllocateSession { opaque: false })
        ));
        assert!(matches!(
            serde_json::from_str::<ControlRequest>(r#"{"type":"AllocateSession","opaque":true}"#),
            Ok(ControlRequest::AllocateSession { opaque: true })
        ));
        assert!(matches!(
            serde_json::from_str::<ControlRequest>(
                r#"{"type":"SupervisorLeaseRenew","requestId":"r","fence":5,"machineId":"spoof"}"#
            ),
            Ok(ControlRequest::SupervisorLeaseRenew(SupervisorLeaseRenew {
                fence: 5,
                ..
            }))
        ));
        assert!(matches!(
            serde_json::from_str::<ControlRequest>(
                r#"{"type":"SupervisorLeaseQuery","requestId":"q"}"#
            ),
            Ok(ControlRequest::SupervisorLeaseQuery(_))
        ));
    }

    fn create_bot_req(name: &str) -> SupervisorBotRequest {
        SupervisorBotRequest::SupervisorBotCreate(SupervisorBotCreate {
            request_id: "create".into(),
            name: name.into(),
        })
    }

    fn lookup_req(supervisor_id: &str) -> SupervisorBotRequest {
        SupervisorBotRequest::SupervisorHolderLookup(SupervisorHolderLookup {
            request_id: "lookup".into(),
            supervisor_id: supervisor_id.into(),
        })
    }

    fn acquire_bot_req(supervisor_id: &str) -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
            request_id: "acquire".into(),
            supervisor_id: Some(supervisor_id.into()),
            checkpoint_id: None,
            force: false,
        })
    }

    fn query_bot_req(supervisor_id: &str) -> SupervisorLeaseRequest {
        SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
            request_id: "query".into(),
            supervisor_id: Some(supervisor_id.into()),
            no_holder_reported: false,
        })
    }

    fn bot_lease_row(
        account: &crate::account::service::AccountState,
        supervisor_id: &str,
    ) -> Option<SupervisorLeaseRecord> {
        lease::current_in(&account.data_dir, LEASE_USER, supervisor_id).expect("read lease row")
    }

    /// The new frames parse as control requests; a lease frame from a daemon that predates
    /// bots (no `supervisorId`) addresses `default`.
    #[test]
    fn supervisor_bot_frames_parse_and_a_v1_frame_addresses_default() {
        let v1 = serde_json::from_str::<ControlRequest>(
            r#"{"type":"SupervisorLeaseAcquire","requestId":"a","force":false}"#,
        );
        let Ok(ControlRequest::SupervisorLeaseAcquire(acquire)) = v1 else {
            panic!("v1 acquire frame must parse");
        };
        assert_eq!(acquire.supervisor_id, None);
        assert_eq!(
            SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire).supervisor_id(),
            lease::DEFAULT_SUPERVISOR_ID
        );
        for frame in [
            r#"{"type":"SupervisorBotList","requestId":"l"}"#,
            r#"{"type":"SupervisorBotCreate","requestId":"c","name":"Work"}"#,
            r#"{"type":"SupervisorBotRename","requestId":"r","supervisorId":"work","name":"W"}"#,
            r#"{"type":"SupervisorBotDelete","requestId":"d","supervisorId":"work"}"#,
            r#"{"type":"SupervisorHolderLookup","requestId":"h","supervisorId":"work"}"#,
            r#"{"type":"SupervisorTokenClaim","requestId":"t","supervisorId":"work","fingerprints":[]}"#,
        ] {
            assert!(
                serde_json::from_str::<ControlRequest>(frame).is_ok(),
                "{frame}"
            );
        }
    }

    /// A v1 lease frame from an old daemon (no `supervisorId`) leases bot `default`, exactly as
    /// before bots existed.
    #[test]
    fn a_v1_lease_frame_without_supervisor_id_leases_default() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let ControlRequest::SupervisorLeaseAcquire(acquire) =
            serde_json::from_str::<ControlRequest>(
                r#"{"type":"SupervisorLeaseAcquire","requestId":"old","force":false}"#,
            )
            .unwrap()
        else {
            panic!("acquire frame");
        };
        let ack = state.answer_supervisor_lease(
            "owned-machine",
            &SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire),
            LEASE_T0,
        );
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(ack.fence, Some(1));
        let row = bot_lease_row(&account, lease::DEFAULT_SUPERVISOR_ID).expect("default row");
        assert_eq!(row.holder_machine_id, "owned-machine");
        assert_eq!(row.supervisor_id, lease::DEFAULT_SUPERVISOR_ID);
        // An explicit `default` reaches the same row.
        let again = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_bot_req("default"),
            LEASE_T0 + 1,
        );
        assert_eq!(again.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(again.fence, Some(1));
    }

    /// Two bots of one account are held at once by two machines; the one-holder rule and the
    /// lease contacts stay per bot.
    #[test]
    fn two_supervisors_of_one_user_both_acquire_and_a_second_machine_on_one_gets_held() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let created =
            state.answer_supervisor_bot("owned-machine", &create_bot_req("Work"), LEASE_T0);
        assert_eq!(created.outcome, SupervisorBotOutcome::Ok, "{created:?}");
        let work = created.bot.expect("created bot").supervisor_id;
        assert_eq!(work, "work");

        let home =
            state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0);
        let office =
            state.answer_supervisor_lease("second-machine", &acquire_bot_req(&work), LEASE_T0);
        assert_eq!(home.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(office.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(home.fence, Some(1));
        assert_eq!(office.fence, Some(1), "fences count per bot");
        assert_eq!(
            home.lease_capable_machines,
            Some(vec!["owned-machine".into()])
        );
        assert_eq!(
            office.lease_capable_machines,
            Some(vec!["second-machine".into()]),
            "lease contacts are per bot"
        );
        assert_eq!(
            bot_lease_row(&account, &work).unwrap().holder_machine_id,
            "second-machine"
        );

        let held =
            state.answer_supervisor_lease("owned-machine", &acquire_bot_req(&work), LEASE_T0 + 1);
        assert_eq!(held.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(held.reason_code.as_deref(), Some("LEASE_HELD"));
        assert_eq!(held.holder_machine_id.as_deref(), Some("second-machine"));
        let list = state.answer_supervisor_bot(
            "owned-machine",
            &SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                request_id: "list".into(),
                hosting: None,
            }),
            LEASE_T0 + 2,
        );
        let holders: Vec<(String, Option<String>)> = list
            .bots
            .expect("bot list")
            .into_iter()
            .map(|bot| {
                (
                    bot.supervisor_id,
                    bot.holder.map(|holder| holder.machine_id),
                )
            })
            .collect();
        assert_eq!(
            holders,
            vec![
                ("default".into(), Some("owned-machine".into())),
                ("work".into(), Some("second-machine".into()))
            ]
        );
    }

    /// D3 at the relay: a list that says what the machine hosts blocks another machine's delete of
    /// that bot, without a lease, until the machine says it hosts none. A plain list says nothing.
    #[test]
    fn a_machine_that_reports_a_hosted_bot_blocks_its_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        state.answer_supervisor_bot("owned-machine", &create_bot_req("work"), LEASE_T0);
        let list = |hosting: Option<&str>| {
            let request = SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                request_id: "list".into(),
                hosting: hosting.map(str::to_owned),
            });
            let ack = state.answer_supervisor_bot("owned-machine", &request, LEASE_T0);
            assert_eq!(ack.outcome, SupervisorBotOutcome::Ok, "{ack:?}");
            let bots = ack.bots.unwrap();
            bots.into_iter()
                .find(|bot| bot.supervisor_id == "work")
                .map(|bot| bot.hosted_by)
        };
        let delete = || {
            let request = SupervisorBotRequest::SupervisorBotDelete(SupervisorBotDelete {
                request_id: "delete".into(),
                supervisor_id: "work".into(),
            });
            state.answer_supervisor_bot("second-machine", &request, LEASE_T0)
        };
        // A read-only standby lists and records nothing.
        set_standby(&account, true);
        assert_eq!(list(Some("work")), Some(Vec::new()));
        set_standby(&account, false);
        assert_eq!(list(Some("work")), Some(vec!["owned-machine".into()]));
        assert_eq!(list(None), Some(vec!["owned-machine".into()]));
        let refused = delete();
        assert_eq!(refused.outcome, SupervisorBotOutcome::Refused);
        assert_eq!(refused.reason_code.as_deref(), Some("SUPERVISOR_HOSTED"));
        assert_eq!(list(Some("")), Some(Vec::new()));
        assert_eq!(delete().outcome, SupervisorBotOutcome::Ok);
        assert_eq!(list(None), None);
    }

    /// `SupervisorHolderLookup` is read-only: it reports the holder but never makes the asker a
    /// lease contact of the bot.
    #[test]
    fn holder_lookup_reports_the_holder_without_adding_a_lease_contact() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());
        state.answer_supervisor_bot("owned-machine", &create_bot_req("work"), LEASE_T0);
        let granted =
            state.answer_supervisor_lease("owned-machine", &acquire_bot_req("work"), LEASE_T0);
        assert_eq!(granted.outcome, SupervisorLeaseOutcome::Granted);

        let lookup =
            state.answer_supervisor_bot("second-machine", &lookup_req("work"), LEASE_T0 + 1);
        assert_eq!(lookup.outcome, SupervisorBotOutcome::Ok);
        let holder = lookup.bot.and_then(|bot| bot.holder).expect("holder");
        assert_eq!(holder.machine_id, "owned-machine");
        assert_eq!(holder.fence, 1);

        let query =
            state.answer_supervisor_lease("owned-machine", &query_bot_req("work"), LEASE_T0 + 2);
        assert_eq!(
            query.lease_capable_machines,
            Some(vec!["owned-machine".into()]),
            "the lookup did not add second-machine"
        );
        // A machine of another account sees nothing of this bot.
        let foreign =
            state.answer_supervisor_bot("other-machine", &lookup_req("work"), LEASE_T0 + 3);
        assert_eq!(foreign.outcome, SupervisorBotOutcome::Refused);
        assert_eq!(
            foreign.reason_code.as_deref(),
            Some(lease::SUPERVISOR_UNKNOWN)
        );
    }

    /// Malformed and unknown bot ids are refused with typed codes before anything is recorded;
    /// a deleted bot cannot be leased again and a held bot cannot be deleted.
    #[test]
    fn unknown_malformed_and_deleted_bots_are_refused_with_typed_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        for bad in ["Work", "../x", "", "1abc", &"a".repeat(33)] {
            let ack =
                state.answer_supervisor_lease("owned-machine", &acquire_bot_req(bad), LEASE_T0);
            assert_eq!(ack.outcome, SupervisorLeaseOutcome::Refused, "{bad:?}");
            assert_eq!(
                ack.reason_code.as_deref(),
                Some("SUPERVISOR_ID_INVALID"),
                "{bad:?}"
            );
        }
        let ghost =
            state.answer_supervisor_lease("owned-machine", &acquire_bot_req("ghost"), LEASE_T0);
        assert_eq!(ghost.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            ghost.reason_code.as_deref(),
            Some(lease::SUPERVISOR_UNKNOWN)
        );
        assert_eq!(bot_lease_row(&account, "ghost"), None);
        let ghost_query =
            state.answer_supervisor_lease("owned-machine", &query_bot_req("ghost"), LEASE_T0);
        assert_eq!(
            ghost_query.reason_code.as_deref(),
            Some(lease::SUPERVISOR_UNKNOWN)
        );

        state.answer_supervisor_bot("owned-machine", &create_bot_req("work"), LEASE_T0);
        let held =
            state.answer_supervisor_lease("owned-machine", &acquire_bot_req("work"), LEASE_T0);
        let delete = |now| {
            state.answer_supervisor_bot(
                "second-machine",
                &SupervisorBotRequest::SupervisorBotDelete(SupervisorBotDelete {
                    request_id: "delete".into(),
                    supervisor_id: "work".into(),
                }),
                now,
            )
        };
        let hosted = delete(LEASE_T0 + 1);
        assert_eq!(hosted.outcome, SupervisorBotOutcome::Refused);
        assert_eq!(hosted.reason_code.as_deref(), Some("SUPERVISOR_HOSTED"));
        let release = state.answer_supervisor_lease(
            "owned-machine",
            &SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                request_id: "release".into(),
                supervisor_id: Some("work".into()),
                fence: held.fence.unwrap(),
                checkpoint_id: None,
                reserved_for: None,
            }),
            LEASE_T0 + 2,
        );
        assert_eq!(release.outcome, SupervisorLeaseOutcome::Released);
        assert_eq!(delete(LEASE_T0 + 3).outcome, SupervisorBotOutcome::Ok);

        let deleted =
            state.answer_supervisor_lease("owned-machine", &acquire_bot_req("work"), LEASE_T0 + 4);
        assert_eq!(deleted.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            deleted.reason_code.as_deref(),
            Some(lease::SUPERVISOR_UNKNOWN)
        );
        let kept = bot_lease_row(&account, "work").expect("the lease row is kept");
        assert!(kept.released);
        let default_delete = state.answer_supervisor_bot(
            "owned-machine",
            &SupervisorBotRequest::SupervisorBotDelete(SupervisorBotDelete {
                request_id: "delete".into(),
                supervisor_id: "default".into(),
            }),
            LEASE_T0 + 5,
        );
        assert_eq!(
            default_delete.reason_code.as_deref(),
            Some("SUPERVISOR_DEFAULT_PROTECTED")
        );
    }

    /// A chat token one bot claimed is refused for another bot of the account, naming the
    /// first; a standby answers reads but refuses changes.
    #[test]
    fn token_claims_conflict_across_bots_and_a_standby_refuses_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        state.answer_supervisor_bot("owned-machine", &create_bot_req("work"), LEASE_T0);
        let token = vec![crate::remote::protocol::SupervisorTokenFingerprint {
            platform: "slack".into(),
            sha256: "0".repeat(64),
        }];
        let send = |machine: &str, bot: &str, fingerprints: Vec<_>, release: Option<u64>| {
            state.answer_supervisor_bot(
                machine,
                &SupervisorBotRequest::SupervisorTokenClaim(SupervisorTokenClaim {
                    request_id: "claim".into(),
                    supervisor_id: bot.into(),
                    fingerprints,
                    replace: release.is_some(),
                    release_before_revision: release,
                }),
                LEASE_T0,
            )
        };
        let claim = |supervisor_id: &str| send("owned-machine", supervisor_id, token.clone(), None);
        let claimed = claim("default");
        assert_eq!(claimed.outcome, SupervisorBotOutcome::Ok);
        assert!(claimed.claim_revision.is_some());
        let refused = claim("work");
        assert_eq!(refused.outcome, SupervisorBotOutcome::Refused);
        assert_eq!(refused.reason_code.as_deref(), Some("CHAT_TOKEN_IN_USE"));
        let conflict = refused.conflict.expect("conflict");
        assert_eq!(conflict.supervisor_id, "default");
        assert_eq!(conflict.platform, "slack");

        // Only the machine holding the bot's lease frees a claim.
        state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0);
        send(
            "second-machine",
            "default",
            Vec::new(),
            claimed.claim_revision,
        );
        assert_eq!(claim("work").outcome, SupervisorBotOutcome::Refused);
        send(
            "owned-machine",
            "default",
            Vec::new(),
            claimed.claim_revision,
        );
        assert_eq!(claim("work").outcome, SupervisorBotOutcome::Ok);

        set_standby(&account, true);
        let create = state.answer_supervisor_bot("owned-machine", &create_bot_req("lab"), LEASE_T0);
        assert_eq!(create.outcome, SupervisorBotOutcome::Unavailable);
        assert_eq!(create.reason_code.as_deref(), Some(LEASE_READ_ONLY));
        let lookup = state.answer_supervisor_bot("owned-machine", &lookup_req("work"), LEASE_T0);
        assert_eq!(lookup.outcome, SupervisorBotOutcome::Ok);
        set_standby(&account, false);
    }

    /// A store with the bot registry advertises `supervisorLeaseV2`; a read-only replica that
    /// predates schema v9 advertises v1 only and answers a non-default bot as unsupported, never
    /// as unknown.
    #[test]
    fn a_pre_v9_standby_advertises_v1_only_and_reports_other_bots_unsupported() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        assert_eq!(
            supervisor_lease_capabilities(&account.data_dir),
            vec![
                SUPERVISOR_LEASE_CAPABILITY.to_string(),
                SUPERVISOR_LEASE_V2_CAPABILITY.to_string()
            ]
        );
        // Turn the store into a pre-v9 replica: drop the registry tables and stop migrations.
        {
            let conn = rusqlite::Connection::open(
                crate::account::store::store_sqlite::sqlite_store_path(&account.data_dir),
            )
            .unwrap();
            conn.execute_batch(
                "DROP TABLE supervisor_registry; DROP TABLE supervisor_token_keys; \
                 DROP TABLE supervisor_token_fingerprints; DROP TABLE supervisor_hosting; \
                 PRAGMA user_version = 8;",
            )
            .unwrap();
        }
        set_standby(&account, true);
        assert_eq!(
            supervisor_lease_capabilities(&account.data_dir),
            vec![SUPERVISOR_LEASE_CAPABILITY.to_string()]
        );
        let ack = state.answer_supervisor_lease("owned-machine", &query_bot_req("work"), LEASE_T0);
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(ack.reason_code.as_deref(), Some(lease::LEASE_UNSUPPORTED));
        let default = state.answer_supervisor_lease("owned-machine", &query_req(), LEASE_T0);
        assert_eq!(default.outcome, SupervisorLeaseOutcome::Released);
        set_standby(&account, false);
    }

    #[test]
    fn first_machine_gets_fence_one_and_second_machine_is_refused_with_the_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());

        let first = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(first.request_id, "acquire");
        assert_eq!(first.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(first.fence, Some(1));
        assert_eq!(first.holder_machine_id.as_deref(), Some("owned-machine"));
        assert_eq!(first.holder_label.as_deref(), Some("Owned Machine"));
        assert_eq!(first.expires_in_secs, Some(lease::TTL_SECS));
        assert_eq!(first.previous_expires_in_secs, None);
        assert_eq!(first.checkpoint_id.as_deref(), Some("ck1"));
        assert_eq!(first.account_machine_count, Some(2));

        let second = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0 + 5,
        );
        assert_eq!(second.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(second.reason_code.as_deref(), Some("LEASE_HELD"));
        assert_eq!(second.holder_machine_id.as_deref(), Some("owned-machine"));
        assert_eq!(second.holder_label.as_deref(), Some("Owned Machine"));
        assert_eq!(second.fence, Some(1));

        let renewed = state.answer_supervisor_lease("owned-machine", &renew_req(1), LEASE_T0 + 20);
        assert_eq!(renewed.outcome, SupervisorLeaseOutcome::Renewed);
        assert_eq!(renewed.expires_in_secs, Some(lease::TTL_SECS));

        let query = state.answer_supervisor_lease("second-machine", &query_req(), LEASE_T0 + 21);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(query.holder_machine_id.as_deref(), Some("owned-machine"));

        // A takeover after expiry + grace reports how long the old holder could still act.
        let expires_at = LEASE_T0 + 20 + lease::TTL_SECS;
        let takeover_at = expires_at + lease::GRACE_SECS;
        let taken = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), false),
            takeover_at,
        );
        assert_eq!(taken.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(taken.fence, Some(2));
        assert_eq!(taken.previous_expires_in_secs, Some(0));
    }

    /// The identity comes from the control socket's bound key, never from the account row
    /// alone: a socket whose bound key differs from the enrolled one cannot act on the lease.
    #[test]
    fn a_socket_without_the_enrolled_key_cannot_act_on_the_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        state
            .inner
            .machine_public_keys
            .lock()
            .insert("owned-machine".into(), "operator-enrolled-key".into());
        let ack =
            state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0);
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            ack.reason_code.as_deref(),
            Some("LEASE_MACHINE_NOT_ENROLLED")
        );
        assert_eq!(lease_row(&account, LEASE_USER), None);

        // A legacy token socket has no bound key at all.
        let ack =
            state.answer_supervisor_lease("legacy-token", &acquire_req(None, false), LEASE_T0);
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            ack.reason_code.as_deref(),
            Some("LEASE_MACHINE_NOT_ENROLLED")
        );
    }

    #[test]
    fn a_machine_of_another_account_cannot_see_or_affect_the_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(held.fence, Some(1));
        let before = lease_row(&account, LEASE_USER).expect("user-1 lease");

        let query = state.answer_supervisor_lease("other-machine", &query_req(), LEASE_T0 + 1);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Released);
        assert_eq!(query.holder_machine_id, None);
        assert_eq!(query.fence, None);
        assert_eq!(query.account_machine_count, Some(1));

        let renew = state.answer_supervisor_lease("other-machine", &renew_req(1), LEASE_T0 + 2);
        assert_eq!(renew.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(renew.holder_machine_id, None);
        let release = state.answer_supervisor_lease(
            "other-machine",
            &release_req(1, None, None),
            LEASE_T0 + 3,
        );
        assert_eq!(release.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(lease_row(&account, LEASE_USER), Some(before.clone()));

        // Its own account has its own lease and fence space.
        let own =
            state.answer_supervisor_lease("other-machine", &acquire_req(None, false), LEASE_T0 + 4);
        assert_eq!(own.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(own.fence, Some(1));
        assert_eq!(own.holder_machine_id.as_deref(), Some("other-machine"));
        assert_eq!(lease_row(&account, LEASE_USER), Some(before));
        assert_eq!(
            lease_row(&account, OTHER_MACHINE_OWNER_ID).map(|row| row.holder_machine_id),
            Some("other-machine".to_string())
        );
    }

    /// A query names the account machines that spoke the lease protocol (the asker included),
    /// never a machine of another account, and forgets a contact past the window.
    #[test]
    fn a_query_lists_the_account_machines_that_spoke_the_lease_protocol() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());

        let first = state.answer_supervisor_lease("second-machine", &query_req(), LEASE_T0);
        assert_eq!(
            first.lease_capable_machines,
            Some(vec!["second-machine".to_string()])
        );

        let held =
            state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0 + 1);
        assert_eq!(held.outcome, SupervisorLeaseOutcome::Granted);
        state.answer_supervisor_lease("other-machine", &query_req(), LEASE_T0 + 2);

        let query = state.answer_supervisor_lease("second-machine", &query_req(), LEASE_T0 + 3);
        assert_eq!(
            query.lease_capable_machines,
            Some(vec![
                "owned-machine".to_string(),
                "second-machine".to_string()
            ]),
            "another account's machine is never listed"
        );
        let foreign = state.answer_supervisor_lease("other-machine", &query_req(), LEASE_T0 + 4);
        assert_eq!(
            foreign.lease_capable_machines,
            Some(vec!["other-machine".to_string()])
        );

        // The holder renews; the second machine stays silent past the window and drops out.
        let late = LEASE_T0 + 3 + LEASE_CONTACT_WINDOW_SECS + 1;
        let renewed = state.answer_supervisor_lease("owned-machine", &query_req(), late);
        assert_eq!(
            renewed.lease_capable_machines,
            Some(vec!["owned-machine".to_string()])
        );
    }

    /// A query that shows the lease free reports the span: its age on the relay clock and the
    /// first machine that told the owner. A second reporter does not replace the first, a
    /// held lease reports no span, and the next grant ends it.
    #[test]
    fn a_free_lease_query_reports_the_no_holder_span_and_its_first_reporter() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());
        let report = |machine: &str, now: u64| {
            state.answer_supervisor_lease(
                machine,
                &SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                    request_id: "query".into(),
                    supervisor_id: None,
                    no_holder_reported: true,
                }),
                now,
            )
        };
        let held =
            state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0);
        let fence = held.fence.expect("fence");
        assert_eq!(
            state
                .answer_supervisor_lease("second-machine", &query_req(), LEASE_T0 + 1)
                .no_holder,
            None,
            "a held lease has no span"
        );
        let released = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(fence, None, None),
            LEASE_T0 + 10,
        );
        assert_eq!(released.outcome, SupervisorLeaseOutcome::Released);

        let free = state.answer_supervisor_lease("second-machine", &query_req(), LEASE_T0 + 70);
        assert_eq!(
            free.no_holder,
            Some(crate::remote::protocol::SupervisorLeaseNoHolder {
                free_for_secs: Some(60),
                since: Some(LEASE_T0 + 10),
                fence: Some(fence),
                reported_by: None,
            })
        );
        assert_eq!(
            report("second-machine", LEASE_T0 + 200)
                .no_holder
                .and_then(|span| span.reported_by)
                .as_deref(),
            Some("second-machine")
        );
        assert_eq!(
            report("owned-machine", LEASE_T0 + 300)
                .no_holder
                .and_then(|span| span.reported_by)
                .as_deref(),
            Some("second-machine"),
            "the first reporter stays"
        );

        let again = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(None, false),
            LEASE_T0 + 400,
        );
        assert_eq!(again.outcome, SupervisorLeaseOutcome::Granted);
        let again_fence = again.fence.expect("fence");
        state.answer_supervisor_lease(
            "owned-machine",
            &release_req(again_fence, None, None),
            LEASE_T0 + 410,
        );
        let next = state.answer_supervisor_lease("second-machine", &query_req(), LEASE_T0 + 420);
        assert_eq!(
            next.no_holder.and_then(|span| span.reported_by),
            None,
            "the grant ended the reported span"
        );
    }

    #[test]
    fn release_reserved_for_a_sibling_hands_over_and_a_foreign_reservation_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        let fence = held.fence.expect("fence");

        let foreign = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(fence, Some("ck-final"), Some("other-machine")),
            LEASE_T0 + 1,
        );
        assert_eq!(foreign.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            foreign.reason_code.as_deref(),
            Some(LEASE_RESERVED_FOR_FOREIGN_MACHINE)
        );
        let row = lease_row(&account, LEASE_USER).expect("row");
        assert!(!row.released);
        assert_eq!(row.reserved_for, None);

        let released = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(fence, Some("ck-final"), Some("second-machine")),
            LEASE_T0 + 2,
        );
        assert_eq!(released.outcome, SupervisorLeaseOutcome::Released);
        assert_eq!(released.checkpoint_id.as_deref(), Some("ck-final"));
        let row = lease_row(&account, LEASE_USER).expect("row");
        assert!(row.released);
        assert_eq!(row.checkpoint_id.as_deref(), Some("ck-final"));
        assert_eq!(row.reserved_for.as_deref(), Some("second-machine"));

        let taken = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck-final"), false),
            LEASE_T0 + 3,
        );
        assert_eq!(taken.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(taken.fence, Some(fence + 1));
        assert_eq!(taken.holder_machine_id.as_deref(), Some("second-machine"));
        assert_eq!(taken.previous_expires_in_secs, Some(0));
    }

    /// Every ack describing a released row says how it was released: a move's target and the
    /// time left of its reservation (0 once lapsed, the target still named), a plain release no
    /// target; a held row reports nothing.
    #[test]
    fn acks_report_a_move_release_and_its_reservation_until_it_lapses() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(held.released, None);
        let fence = held.fence.expect("fence");

        let moved = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(fence, Some("ck-final"), Some("second-machine")),
            LEASE_T0 + 1,
        );
        let report = moved.released.expect("a move release is reported");
        assert_eq!(report.reserved_for.as_deref(), Some("second-machine"));
        assert!(report.reserved_for_label.is_some(), "the target's label");
        assert_eq!(
            report.reservation_expires_in_secs,
            Some(lease::RESERVATION_SECS)
        );

        let query = state.answer_supervisor_lease("owned-machine", &query_req(), LEASE_T0 + 31);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Released);
        let report = query.released.expect("reported on a query");
        assert_eq!(
            report.reservation_expires_in_secs,
            Some(lease::RESERVATION_SECS - 30)
        );

        let lapsed = state.answer_supervisor_lease(
            "owned-machine",
            &query_req(),
            LEASE_T0 + 1 + lease::RESERVATION_SECS,
        );
        let report = lapsed.released.expect("still reported once lapsed");
        assert_eq!(report.reserved_for.as_deref(), Some("second-machine"));
        assert_eq!(report.reservation_expires_in_secs, Some(0));

        let again = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck-final"), false),
            LEASE_T0 + 2 + lease::RESERVATION_SECS,
        );
        assert_eq!(again.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(again.released, None);
        let plain = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(again.fence.expect("fence"), None, None),
            LEASE_T0 + 3 + lease::RESERVATION_SECS,
        );
        assert_eq!(
            plain.released,
            Some(crate::remote::protocol::SupervisorLeaseReleased {
                final_checkpoint: Some(false),
                ..Default::default()
            }),
            "it recorded no checkpoint of its own"
        );
    }

    #[test]
    fn bump_lease_epoch_puts_the_new_epoch_in_the_next_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held =
            state.answer_supervisor_lease("owned-machine", &acquire_req(None, false), LEASE_T0);
        assert_eq!(held.fence, Some(1));

        assert_eq!(bump_supervisor_lease_epoch(&account.data_dir), Ok(1));
        let stale = state.answer_supervisor_lease("owned-machine", &renew_req(1), LEASE_T0 + 1);
        assert_eq!(stale.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(stale.reason_code.as_deref(), Some("LEASE_NOT_HOLDER"));

        let next = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(None, false),
            LEASE_T0 + 2,
        );
        assert_eq!(next.outcome, SupervisorLeaseOutcome::Granted);
        let fence = next.fence.expect("fence");
        assert_eq!(fence >> 32, 1);
        assert_eq!(fence, (1 << 32) | 1);

        // The bump is a write: a standby refuses it like every other account write.
        set_standby(&account, true);
        let refused = bump_supervisor_lease_epoch(&account.data_dir).expect_err("read-only");
        assert!(refused.contains("ACCOUNT_STORE_READ_ONLY"), "{refused}");
    }

    /// The standby never extends a lease past the replicated `expires_at`: `renewed` only while
    /// a full TTL from now still fits, `unavailable` after that (the holder keeps the deadline of
    /// its last primary grant), and `LEASE_NOT_HOLDER` once the replicated expiry has passed.
    #[test]
    fn standby_never_renews_past_the_replicated_expiry_and_refuses_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(held.fence, Some(1));
        let replicated = lease_row(&account, LEASE_USER).expect("row");
        assert_eq!(replicated.expires_at, LEASE_T0 + lease::TTL_SECS);
        set_standby(&account, true);

        let acquire = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), true),
            LEASE_T0 + 1,
        );
        assert_eq!(acquire.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(
            acquire.reason_code.as_deref(),
            Some("ACCOUNT_STORE_READ_ONLY")
        );
        let release = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(1, None, None),
            LEASE_T0 + 2,
        );
        assert_eq!(release.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(
            release.reason_code.as_deref(),
            Some("ACCOUNT_STORE_READ_ONLY")
        );

        // A full TTL from now still ends at the replicated expiry: renewed, capped at it.
        let renewed = state.answer_supervisor_lease("owned-machine", &renew_req(1), LEASE_T0);
        assert_eq!(renewed.outcome, SupervisorLeaseOutcome::Renewed);
        assert_eq!(renewed.fence, Some(1));
        assert_eq!(renewed.expires_in_secs, Some(lease::TTL_SECS));

        // Later the standby cannot promise a full TTL: unavailable, with the replicated expiry.
        let later = LEASE_T0 + lease::RENEW_SECS;
        let capped = state.answer_supervisor_lease("owned-machine", &renew_req(1), later);
        assert_eq!(capped.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(
            capped.reason_code.as_deref(),
            Some("ACCOUNT_STORE_READ_ONLY")
        );
        assert_eq!(capped.fence, Some(1));
        assert_eq!(
            capped.expires_in_secs,
            Some(lease::TTL_SECS - lease::RENEW_SECS)
        );
        let last_second = state.answer_supervisor_lease(
            "owned-machine",
            &renew_req(1),
            replicated.expires_at - 1,
        );
        assert_eq!(last_second.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(last_second.expires_in_secs, Some(1));

        let wrong_fence = state.answer_supervisor_lease("owned-machine", &renew_req(2), later);
        assert_eq!(wrong_fence.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(wrong_fence.reason_code.as_deref(), Some("LEASE_NOT_HOLDER"));
        let wrong_holder = state.answer_supervisor_lease("second-machine", &renew_req(1), later);
        assert_eq!(wrong_holder.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(
            wrong_holder.reason_code.as_deref(),
            Some("LEASE_NOT_HOLDER")
        );
        let query = state.answer_supervisor_lease("second-machine", &query_req(), later);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(query.reason_code.as_deref(), Some("LEASE_HELD"));
        assert_eq!(
            query.expires_in_secs,
            Some(lease::TTL_SECS - lease::RENEW_SECS)
        );

        // Once the replicated expiry passed, the holder is told it no longer holds.
        let expired =
            state.answer_supervisor_lease("owned-machine", &renew_req(1), replicated.expires_at);
        assert_eq!(expired.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(expired.reason_code.as_deref(), Some("LEASE_NOT_HOLDER"));
        assert_eq!(expired.expires_in_secs, Some(0));
        // The query never reports an expiry past the replicated one either.
        let after_grace = replicated.expires_at + lease::GRACE_SECS;
        let query = state.answer_supervisor_lease("second-machine", &query_req(), after_grace);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Released);
        assert_eq!(
            lease_row(&account, LEASE_USER),
            Some(replicated.clone()),
            "never written"
        );

        // The replica now names another holder: the old holder's renew is refused.
        set_standby(&account, false);
        let taken = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), false),
            after_grace,
        );
        assert_eq!(taken.fence, Some(2));
        set_standby(&account, true);
        let stale = state.answer_supervisor_lease("owned-machine", &renew_req(1), after_grace + 1);
        assert_eq!(stale.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(stale.holder_machine_id.as_deref(), Some("second-machine"));
    }

    /// Failback: the holder ran on the primary's grant, the primary went down, the standby
    /// served renews without extending the lease, and the primary came back. No other machine
    /// can take the row until both the replicated expiry plus grace and the restarted primary's
    /// startup quarantine have passed; the takeover reports the quarantine as the time the old
    /// holder may still run.
    #[test]
    fn failback_primary_quarantines_takeover_until_ttl_plus_grace_after_start() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(held.fence, Some(1));
        let expires_at = LEASE_T0 + lease::TTL_SECS;

        // Primary down: the standby never extends the lease.
        set_standby(&account, true);
        let on_standby = state.answer_supervisor_lease(
            "owned-machine",
            &renew_req(1),
            LEASE_T0 + lease::RENEW_SECS,
        );
        assert_eq!(on_standby.outcome, SupervisorLeaseOutcome::Unavailable);
        assert_eq!(
            lease_row(&account, LEASE_USER).map(|row| row.expires_at),
            Some(expires_at)
        );

        // The primary comes back right after the replicated expiry.
        set_standby(&account, false);
        let started_at = expires_at + 10;
        restart_relay_at(&state, started_at);
        let quarantine_end = lease_quarantine_end(started_at);
        assert_eq!(
            quarantine_end,
            started_at + lease::TTL_SECS + lease::GRACE_SECS
        );

        // Past expiry + grace by the row, but inside the quarantine: held, even with force.
        let probe_at = expires_at + lease::GRACE_SECS;
        for force in [false, true] {
            let refused = state.answer_supervisor_lease(
                "second-machine",
                &acquire_req(Some("ck1"), force),
                probe_at,
            );
            assert_eq!(refused.outcome, SupervisorLeaseOutcome::Refused);
            assert_eq!(refused.reason_code.as_deref(), Some("LEASE_HELD"));
            assert_eq!(refused.holder_machine_id.as_deref(), Some("owned-machine"));
            assert_eq!(
                refused.expires_in_secs,
                Some(quarantine_end - lease::GRACE_SECS - probe_at)
            );
        }
        let query = state.answer_supervisor_lease("second-machine", &query_req(), probe_at);
        assert_eq!(query.outcome, SupervisorLeaseOutcome::Refused);
        assert_eq!(query.reason_code.as_deref(), Some("LEASE_HELD"));
        let last_second = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), false),
            quarantine_end - 1,
        );
        assert_eq!(last_second.reason_code.as_deref(), Some("LEASE_HELD"));
        let row = lease_row(&account, LEASE_USER).expect("row");
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence),
            ("owned-machine", 1)
        );

        // The row's own holder is not quarantined.
        let own_query = state.answer_supervisor_lease("owned-machine", &query_req(), probe_at);
        assert_eq!(
            own_query.outcome,
            SupervisorLeaseOutcome::Released,
            "expired by the row"
        );

        let taken = state.answer_supervisor_lease(
            "second-machine",
            &acquire_req(Some("ck1"), false),
            quarantine_end,
        );
        assert_eq!(taken.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(taken.fence, Some(2));
        assert_eq!(taken.previous_expires_in_secs, Some(0));
    }

    /// A grant that displaces another machine's row during the quarantine (here a released
    /// row, which the quarantine does not hold) reports the remaining quarantine as the time the
    /// previous holder may still run.
    #[test]
    fn quarantine_remaining_is_reported_as_previous_expiry_on_a_takeover() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        let released = state.answer_supervisor_lease(
            "owned-machine",
            &release_req(held.fence.unwrap(), None, None),
            LEASE_T0 + 1,
        );
        assert_eq!(released.outcome, SupervisorLeaseOutcome::Released);

        restart_relay_at(&state, LEASE_T0 + 2);
        let at = LEASE_T0 + 10;
        let taken =
            state.answer_supervisor_lease("second-machine", &acquire_req(Some("ck1"), false), at);
        assert_eq!(taken.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(taken.fence, Some(2));
        assert_eq!(
            taken.previous_expires_in_secs,
            Some(lease_quarantine_end(LEASE_T0 + 2) - at)
        );

        // The holder itself re-acquiring its own row is not a takeover: no quarantine wait.
        let own =
            state.answer_supervisor_lease("second-machine", &acquire_req(None, false), at + 1);
        assert_eq!(own.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(own.fence, Some(2));
        assert_eq!(own.previous_expires_in_secs, None);
    }

    /// F4 MINOR-1: a replica promoted after missing an A->B takeover restores A's row, so A's
    /// own re-acquire inside the startup quarantine must wait out the quarantine (B may still
    /// run unseen). Outside the quarantine the own-row wait is the row's own expiry plus grace.
    #[test]
    fn an_own_row_reacquire_waits_out_the_quarantine_and_only_the_row_outside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, account) = lease_relay(tmp.path());
        let held = state.answer_supervisor_lease(
            "owned-machine",
            &acquire_req(Some("ck1"), false),
            LEASE_T0,
        );
        assert_eq!(held.fence, Some(1));
        // The promoted replica's epoch makes A's restored fence-1 row an older-epoch own row.
        assert_eq!(bump_supervisor_lease_epoch(&account.data_dir), Ok(1));
        restart_relay_at(&state, LEASE_T0 + 5);
        let quarantine_end = lease_quarantine_end(LEASE_T0 + 5);

        let at = LEASE_T0 + 10;
        let own =
            state.answer_supervisor_lease("owned-machine", &acquire_req(Some("ck1"), false), at);
        assert_eq!(own.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(own.fence, Some((1 << 32) | 1));
        let row_based = LEASE_T0 + lease::TTL_SECS + lease::GRACE_SECS - at;
        let wait = own
            .previous_expires_in_secs
            .expect("an own-row re-acquire reports a wait");
        assert!(
            wait >= quarantine_end - at,
            "{wait} < remaining quarantine {}",
            quarantine_end - at
        );
        assert_eq!(wait, row_based.max(quarantine_end - at));

        // Outside the quarantine the own-row wait is row-based again.
        assert_eq!(bump_supervisor_lease_epoch(&account.data_dir), Ok(2));
        let later = quarantine_end + 1;
        let row = lease_row(&account, LEASE_USER).expect("row");
        let again =
            state.answer_supervisor_lease("owned-machine", &acquire_req(Some("ck1"), false), later);
        assert_eq!(again.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(
            again.previous_expires_in_secs,
            Some(
                row.expires_at
                    .saturating_add(lease::GRACE_SECS)
                    .saturating_sub(later)
            )
        );
    }

    #[test]
    fn a_new_relay_starts_its_lease_quarantine_at_process_start() {
        let before = current_time_secs();
        let state = test_state(vec![]);
        let after = current_time_secs();
        let until = state.inner.lease_quarantine_until.load(Ordering::Relaxed);
        assert!(
            (lease_quarantine_end(before)..=lease_quarantine_end(after)).contains(&until),
            "{until} not within start + TTL + GRACE"
        );
    }

    #[test]
    fn a_relay_without_account_state_answers_lease_unsupported() {
        let state = test_state(vec![]);
        for request in [
            acquire_req(None, false),
            renew_req(1),
            release_req(1, None, None),
            query_req(),
        ] {
            let ack = state.answer_supervisor_lease("any-machine", &request, LEASE_T0);
            assert_eq!(ack.outcome, SupervisorLeaseOutcome::Unavailable);
            assert_eq!(ack.reason_code.as_deref(), Some(lease::LEASE_UNSUPPORTED));
            assert_eq!(ack.request_id, request.request_id());
        }
    }

    /// End to end over the control socket: the challenge advertises the capability, and a
    /// machine id inside the request frame is ignored in favor of the authenticated one.
    #[tokio::test]
    async fn control_socket_serves_lease_requests_bound_to_the_authenticated_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let ident = identity(31, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        add_second_machine(&account);
        account
            .mutate(|store| {
                store
                    .machines
                    .get_mut("rec-owned")
                    .expect("rec-owned fixture")
                    .public_key = ident.public_key.clone();
                Ok(())
            })
            .expect("pin enrolled public key");
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) = spawn_test_relay_with_account_state(state, Some(account.clone())).await;

        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        assert_eq!(
            challenge.capabilities,
            vec![
                SUPERVISOR_LEASE_CAPABILITY.to_string(),
                SUPERVISOR_LEASE_V2_CAPABILITY.to_string()
            ]
        );
        let auth = ControlAuth {
            enrollment_token: None,
            machine_id: ident.machine_id.clone(),
            display_name: ident.display_name.clone(),
            public_key: ident.public_key.clone(),
            timestamp: challenge.timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                &ident,
                challenge.audience.as_deref().unwrap(),
                &challenge.nonce,
                challenge.timestamp,
            )
            .unwrap(),
            device_key: None,
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let response: ControlAuthResponse = receive_json(&mut socket).await;
        assert!(response.success, "{:?}", response.error);

        socket
            .send(TMessage::Text(
                r#"{"type":"SupervisorLeaseAcquire","requestId":"r1","machineId":"second-machine","force":false}"#.into(),
            ))
            .await
            .unwrap();
        let ack: SupervisorLeaseAck = receive_json(&mut socket).await;
        assert_eq!(ack.request_id, "r1");
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Granted);
        assert_eq!(ack.fence, Some(1));
        assert_eq!(ack.holder_machine_id.as_deref(), Some("owned-machine"));
        assert_eq!(ack.account_machine_count, Some(2));
        assert_eq!(
            lease_row(&account, LEASE_USER).map(|row| row.holder_machine_id),
            Some("owned-machine".to_string())
        );
        relay.abort();
    }

    /// Rolling handover (plan todo 9): predecessor and successor daemon of one machine open two
    /// control sessions (one registration per generation). Both are bound to the same machine
    /// id, so both get lease acks for that machine and the same fence: the predecessor's until
    /// its commit, then the successor's renew of the handed-over fence, without an acquire.
    #[tokio::test]
    async fn two_control_sessions_of_one_machine_both_get_acks_for_the_same_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let ident = identity(32, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        add_second_machine(&account);
        account
            .mutate(|store| {
                store
                    .machines
                    .get_mut("rec-owned")
                    .expect("rec-owned fixture")
                    .public_key = ident.public_key.clone();
                Ok(())
            })
            .expect("pin enrolled public key");
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) = spawn_test_relay_with_account_state(state, Some(account.clone())).await;

        let mut predecessor = connect_control(&base, &ident).await;
        predecessor
            .send(TMessage::Text(
                r#"{"type":"SupervisorLeaseAcquire","requestId":"a1","force":false}"#.into(),
            ))
            .await
            .unwrap();
        let granted: SupervisorLeaseAck = receive_json(&mut predecessor).await;
        assert_eq!(granted.outcome, SupervisorLeaseOutcome::Granted);
        let fence = granted.fence.expect("fence");

        let renew = |id: &str| {
            format!(r#"{{"type":"SupervisorLeaseRenew","requestId":"{id}","fence":{fence}}}"#)
        };
        // The predecessor renews up to its commit ...
        predecessor
            .send(TMessage::Text(renew("p1").into()))
            .await
            .unwrap();
        let by_predecessor: SupervisorLeaseAck = receive_json(&mut predecessor).await;
        // ... then the successor opens its own control session and renews the handed fence.
        let mut successor = connect_control(&base, &ident).await;
        successor
            .send(TMessage::Text(renew("s1").into()))
            .await
            .unwrap();
        let by_successor: SupervisorLeaseAck = receive_json(&mut successor).await;
        for (ack, id) in [(&by_predecessor, "p1"), (&by_successor, "s1")] {
            assert_eq!(ack.request_id, id);
            assert_eq!(ack.outcome, SupervisorLeaseOutcome::Renewed);
            assert_eq!(ack.fence, Some(fence), "same fence on both sessions");
            assert_eq!(ack.holder_machine_id.as_deref(), Some("owned-machine"));
        }
        assert_eq!(
            lease_row(&account, LEASE_USER).map(|row| row.fence),
            Some(fence)
        );
        relay.abort();
    }

    /// Opens an Ed25519-authenticated control socket for `ident` and asserts it was admitted.
    async fn connect_control(
        base: &str,
        ident: &crate::remote::auth::MachineIdentity,
    ) -> TestSocket {
        connect_control_with_device_key(base, ident, None).await
    }

    async fn connect_control_with_device_key(
        base: &str,
        ident: &crate::remote::auth::MachineIdentity,
        device_key: Option<&str>,
    ) -> TestSocket {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
            .await
            .unwrap();
        let challenge: ControlChallenge = receive_json(&mut socket).await;
        let auth = ControlAuth {
            enrollment_token: None,
            machine_id: ident.machine_id.clone(),
            display_name: ident.display_name.clone(),
            public_key: ident.public_key.clone(),
            timestamp: challenge.timestamp,
            signature: crate::remote::auth::sign_control_challenge(
                ident,
                challenge.audience.as_deref().unwrap(),
                &challenge.nonce,
                challenge.timestamp,
            )
            .unwrap(),
            device_key: device_key.map(str::to_owned),
        };
        socket
            .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let response: ControlAuthResponse = receive_json(&mut socket).await;
        assert!(response.success, "{:?}", response.error);
        socket
    }

    const TOUCH_WAIT: Duration = Duration::from_secs(10);

    fn set_owned_last_seen(account: &crate::account::service::AccountState, last_seen_at: u64) {
        account
            .mutate(|store| {
                store
                    .machines
                    .get_mut("rec-owned")
                    .expect("rec-owned fixture")
                    .last_seen_at = last_seen_at;
                Ok(())
            })
            .expect("set last_seen_at");
    }

    fn owned_last_seen(account: &crate::account::service::AccountState) -> u64 {
        account.load().unwrap().machines["rec-owned"].last_seen_at
    }

    /// Pins the fixture's `rec-owned` to `ident` with a stale `last_seen_at`.
    fn pin_owned_record(
        account: &crate::account::service::AccountState,
        ident: &crate::remote::auth::MachineIdentity,
        device_key: Option<String>,
    ) {
        account
            .mutate(|store| {
                let record = store
                    .machines
                    .get_mut("rec-owned")
                    .expect("rec-owned fixture");
                record.public_key = ident.public_key.clone();
                record.device_key = device_key;
                Ok(())
            })
            .expect("pin enrolled public key");
        set_owned_last_seen(account, 5);
    }

    fn seed_enrollment_code(account: &crate::account::service::AccountState, code: &str) {
        account
            .mutate(|store| {
                store.enrollment_codes.insert(
                    crate::remote::auth::enrollment_code_hash(code),
                    crate::account::store::EnrollmentCodeRecord {
                        user_id: LEASE_USER.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: crate::account::store::now_secs() + 3600,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .expect("seed enrollment code");
    }

    /// Enrolls `ident` through the relay's embedded account routes with `device_key`.
    async fn enroll_over_relay(
        http: &str,
        ident: &crate::remote::auth::MachineIdentity,
        code: &str,
        device_key: &str,
    ) -> (StatusCode, serde_json::Value) {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let challenge: serde_json::Value = client
            .post(format!("{http}/api/account/v1/machines/enroll/challenge"))
            .json(&serde_json::json!({ "machineId": ident.machine_id }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let nonce = challenge["nonce"].as_str().expect("challenge nonce");
        let now = crate::account::store::now_secs();
        let code_hash = crate::remote::auth::enrollment_code_hash(code);
        let request = crate::remote::account_protocol::AccountEnrollRequest {
            api_version: 1,
            enrollment_code: code.into(),
            machine_id: ident.machine_id.clone(),
            display_name: ident.display_name.clone(),
            public_key: ident.public_key.clone(),
            attach_public_key: ident.public_key.clone(),
            platform: crate::remote::machine_protocol::Platform::Linux,
            app_version: "2026.1217.1".into(),
            nonce: nonce.into(),
            timestamp: now,
            signature: crate::remote::auth::sign_account_enrollment(
                ident,
                "https://relay.test",
                &code_hash,
                nonce,
                now,
            )
            .unwrap(),
            device_key: Some(device_key.into()),
        };
        let response = client
            .post(format!("{http}/api/account/v1/machines/enroll"))
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap())
    }

    /// Closes `control` and waits until the relay has unregistered its channel.
    async fn close_control(state: &RelayState, mut control: TestSocket) {
        let mut unregistrations = state.inner.control_unregistrations.subscribe();
        let before = *unregistrations.borrow_and_update();
        control.send(TMessage::Close(None)).await.unwrap();
        timeout(
            TOUCH_WAIT,
            unregistrations.wait_for(|count| *count > before),
        )
        .await
        .expect("the relay unregisters a closed control channel")
        .expect("relay state alive");
    }

    /// Plan todo 2 (13): a device-key enroll never takes over a record whose control channel is
    /// live on this relay, and takes it over once that channel has closed.
    #[tokio::test]
    async fn device_key_takeover_waits_until_the_live_control_channel_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let original = identity(33, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        let key = "d".repeat(64);
        pin_owned_record(&account, &original, Some(key.clone()));
        seed_enrollment_code(&account, "code-while-live");
        seed_enrollment_code(&account, "code-after-close");
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
        let http = base.replacen("ws://", "http://", 1);

        let control = connect_control(&base, &original).await;
        let (status, while_live) = enroll_over_relay(
            &http,
            &identity(34, "reinstall-while-live"),
            "code-while-live",
            &key,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{while_live}");
        let extra = while_live["machineRecordId"].as_str().unwrap().to_string();
        assert_ne!(extra, "rec-owned", "a live record is never taken over");

        // The owner removes the extra record, so rec-owned is the device's only record again.
        let revoked = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{http}/api/account/v1/machines/{extra}/revoke"))
            .bearer_auth("session-token")
            .send()
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
        close_control(&state, control).await;

        let (status, after_close) = enroll_over_relay(
            &http,
            &identity(35, "reinstall-after-close"),
            "code-after-close",
            &key,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after_close}");
        assert_eq!(after_close["machineRecordId"], "rec-owned");
        assert_eq!(after_close["enrollmentEpoch"], "2");
        relay.abort();
    }

    /// Plan todo 2 (14): admission and an open channel refresh `last_seen_at`.
    #[tokio::test]
    async fn control_channel_refreshes_last_seen_on_admission_and_while_open() {
        let tmp = tempfile::tempdir().unwrap();
        let ident = identity(36, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        pin_owned_record(&account, &ident, None);
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        *state.inner.machine_touch_interval.lock() = Some(Duration::from_millis(50));
        let mut touches = state.inner.machine_touches.subscribe();
        let (base, relay) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
        let connected_at = crate::account::store::now_secs();

        let _control = connect_control(&base, &ident).await;
        assert!(
            owned_last_seen(&account) >= connected_at,
            "admission records a sighting"
        );

        set_owned_last_seen(&account, 5);
        // Touches run one after another, so the second one counted after the reset started
        // after the reset committed.
        let after_reset = *touches.borrow_and_update();
        timeout(
            TOUCH_WAIT,
            touches.wait_for(|count| *count >= after_reset + 2),
        )
        .await
        .expect("an open channel is touched periodically")
        .expect("relay state alive");
        assert!(owned_last_seen(&account) >= connected_at);
        relay.abort();
    }

    /// Plan todo 2 (14): closing a channel is not a sighting, so a gone machine never reads as
    /// online for the freshness window; a reconnect of the bound key is one.
    #[tokio::test]
    async fn closing_a_control_channel_does_not_refresh_last_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let ident = identity(37, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        pin_owned_record(&account, &ident, None);
        // The default 120 s interval: no periodic touch fires during this test.
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
        let control = connect_control(&base, &ident).await;
        set_owned_last_seen(&account, 5);

        close_control(&state, control).await;
        assert_eq!(owned_last_seen(&account), 5, "a close is not a sighting");

        let reconnected_at = crate::account::store::now_secs();
        let _again = connect_control(&base, &ident).await;
        assert!(
            owned_last_seen(&account) >= reconnected_at,
            "re-admitting an already-bound key records a sighting"
        );
        relay.abort();
    }

    fn owned_device_key(account: &crate::account::service::AccountState) -> Option<String> {
        let store = account.load().unwrap();
        store.machines["rec-owned"].device_key.clone()
    }

    /// F4 backfill end-to-end: a pre-upgrade keyless enrolled machine backfills its device key on
    /// control-channel admission (without overwriting on a later reconnect with another key), and
    /// after it goes offline a reinstall with a new identity takes over that record (1 record,
    /// epoch 2).
    #[tokio::test]
    async fn control_channel_backfills_keyless_record_then_reinstall_takes_it_over() {
        let tmp = tempfile::tempdir().unwrap();
        let original = identity(38, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        pin_owned_record(&account, &original, None);
        assert_eq!(owned_device_key(&account), None);
        seed_enrollment_code(&account, "code-reinstall");
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
        let http = base.replacen("ws://", "http://", 1);

        let key = "f".repeat(64);
        let control = connect_control_with_device_key(&base, &original, Some(&key)).await;
        let backfilled = owned_device_key(&account);
        assert_eq!(backfilled.as_deref(), Some(key.as_str()));
        close_control(&state, control).await;

        // Reconnecting with a different key must never overwrite the backfilled key.
        let other_key = "e".repeat(64);
        let reconnect = connect_control_with_device_key(&base, &original, Some(&other_key)).await;
        let after_reconnect = owned_device_key(&account);
        assert_eq!(after_reconnect.as_deref(), Some(key.as_str()));
        close_control(&state, reconnect).await;

        // After the machine goes offline, a reinstall with a new identity and the same device key
        // takes over the backfilled record instead of creating a duplicate.
        let (status, body) = enroll_over_relay(
            &http,
            &identity(39, "reinstall-after-backfill"),
            "code-reinstall",
            &key,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["machineRecordId"], "rec-owned");
        assert_eq!(body["enrollmentEpoch"], "2");
        let owned: Vec<_> = account
            .load()
            .unwrap()
            .machines
            .into_values()
            .filter(|machine| machine.owner_user_id == LEASE_USER)
            .collect();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].machine_id, "reinstall-after-backfill");
        assert_eq!(owned[0].device_key.as_deref(), Some(key.as_str()));
        relay.abort();
    }

    #[tokio::test]
    async fn control_channel_with_omitted_device_key_leaves_record_keyless() {
        fn fixed_key(_: &str) -> Option<String> {
            Some("d".repeat(64))
        }

        let tmp = tempfile::tempdir().unwrap();
        let original = identity(40, "owned-machine");
        let account = test_account_state(
            tmp.path(),
            LEASE_USER,
            "session-token",
            "owned-machine",
            "other-machine",
        );
        pin_owned_record(&account, &original, None);
        assert_eq!(owned_device_key(&account), None);
        let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
        let (base, relay) =
            spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
        let http = base.replacen("ws://", "http://", 1);

        let client = crate::remote::relay_client::RelayClient::new(&http, "");
        let record = crate::account::enroll_client::AccountEnrollmentRecord {
            account_id: LEASE_USER.into(),
            machine_record_id: "rec-owned".into(),
            account_origin: http.clone(),
            relay_origin: http,
            enrollment_epoch: "1".into(),
            enrolled_at: 1,
            device_key_omitted: true,
        };
        let computed = client
            .control_device_key_for_record(&record, fixed_key)
            .await;
        assert_eq!(
            computed, None,
            "persisted device_key_omitted must suppress ControlAuth.device_key"
        );

        let control = connect_control_with_device_key(&base, &original, computed.as_deref()).await;
        assert_eq!(
            owned_device_key(&account),
            None,
            "control connect without a device key must leave device_key NULL in the server DB"
        );
        close_control(&state, control).await;
        relay.abort();
    }
}
