//! Host end of the WebRTC DataChannel direct path for browser and mobile-webview clients
//! (D1.3-D1.5, D1.8, D1.10-D1.12).
//!
//! Signalling never leaves the attach tunnel. A client that already holds an authenticated
//! attach session posts its SDP offer to `POST /api/v1/direct/webrtc/offer` through it, and the
//! gateway admits only connections such a session registered (D1.12). The host binds UDP only
//! then, gathers host and server-reflexive candidates on the sockets the peer itself uses
//! (D1.11), answers without trickle ICE, and drives a sans-I/O `str0m` peer from one task. The
//! single reliable ordered DataChannel carries exactly the bytes of an opaque relay session: the
//! Noise IK attach handshake bound to the issued `fxw1|<uuid>` session id, then
//! [`serve_secure_gateway`], FXMUX1 included (D1.5).
//!
//! Randomness (D1.10): the ICE credentials come from the OS RNG here, because str0m's own
//! `IceCreds::new` draws from a non-cryptographic generator. DTLS keys and randoms come from the
//! rust-crypto provider's OS RNG and SCTP's from `rand`'s thread RNG; both are CSPRNGs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use str0m::change::SdpOffer;
use str0m::channel::{ChannelId, Reliability};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, IceConnectionState, IceCreds, Input, Output, Rtc};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::PollSender;

use crate::direct_api::DIRECT_SESSION_LIFETIME;
use crate::{DirectGatewayContext, Refusal};
use ferryx_foundation::attach_identity::AttachIdentity;
use ferryx_paired_host::direct::{
    discover_public_endpoint, discover_public_endpoint_v6, is_host_candidate_ip,
    is_transient_recv_error, list_interface_ips, resolve_stun_names, STUN_BINDING_RESPONSE,
    STUN_MAGIC_COOKIE,
};
use ferryx_paired_host::direct_connect::DEFAULT_STUN_SERVERS;
use ferryx_remote_core::attach_crypto::AttachError;
use ferryx_remote_core::direct_lease::unix_now_secs;
use ferryx_remote_core::machine_http::{machine_error, machine_error_with_details};
use ferryx_remote_core::session_transport::{
    connect_registered_gateway, establish_session, serve_secure_gateway, SessionTransport,
};

mod receive_window;
pub use receive_window::DirectRtc;

/// Kill switch, read per request: `0` refuses offers and drops the capability.
pub const DIRECT_WEBRTC_ENV: &str = "FERRYX_DIRECT_WEBRTC";
pub const DIRECT_WEBRTC_CAPABILITY: &str = "directWebRtcV1";
/// Capability field: the STUN servers a client gathers with, as `RTCIceServer` URLs.
pub const STUN_SERVERS_CAPABILITY: &str = "stunServers";
pub const MAX_WEBRTC_OFFER_BYTES: usize = 16 * 1024;
pub const WEBRTC_SESSION_PREFIX: &str = "fxw1|";
/// Candidate gathering budget before the answer (non-trickle ICE, D1.4).
pub const ICE_GATHER_BUDGET: Duration = Duration::from_millis(1500);
/// Largest DataChannel message the host writes; small enough for every browser's SCTP.
pub const DATA_CHANNEL_CHUNK: usize = 16 * 1024;

/// Chunks queued from the session towards the peer (at most 128 KiB).
const OUTBOUND_QUEUE: usize = 8;
/// Peer messages queued towards the session.
const INBOUND_QUEUE: usize = 32;
/// Peer bytes held while the session is not reading; above it the receive window closes, so the
/// peer's SCTP congestion control backs off instead of the host buffering without bound.
const INBOUND_HIGH_WATER: usize = 1024 * 1024;
/// Counted against [`INBOUND_HIGH_WATER`] for each message besides its bytes: about what queueing
/// one costs, so a peer cannot fill memory with tiny messages.
const MESSAGE_OVERHEAD: usize = 64;
const NET_QUEUE: usize = 256;
/// ICE sockets per address family (one per usable interface address).
const MAX_SOCKETS_PER_FAMILY: usize = 4;
const MAX_DATAGRAM: usize = 2048;
/// str0m reports "no timer" as a far-future instant; the loop still wakes this often.
const MAX_TIMER_SLEEP: Duration = Duration::from_secs(1);
/// How long a closing peer may take to get queued bytes acknowledged before it shuts down.
const CLOSE_DRAIN_BUDGET: Duration = Duration::from_secs(2);
/// How long a session may go without reading once its peer is gone, before it is dropped with the
/// bytes it left. Each read renews it; the gap between two reads is the time the gateway takes to
/// accept one frame of at most 64 KiB.
pub const CLOSED_READ_BUDGET: Duration = Duration::from_secs(120);
const STUN_BINDING_ERROR_RESPONSE: u16 = 0x0111;
/// Failure reason when no ICE socket can be bound, e.g. a denied OS firewall prompt (D1.11).
pub const UDP_BLOCKED_REASON: &str = "udp_blocked";
const MAX_NONCE_LEN: usize = 128;

pub fn webrtc_direct_enabled() -> bool {
    std::env::var(DIRECT_WEBRTC_ENV)
        .map(|value| value.trim() != "0")
        .unwrap_or(true)
}

/// `directWebRtcV1` and the STUN servers as ready `stun:host:port` URLs; nothing while the kill
/// switch is off.
pub fn webrtc_capability_fields(
    enabled: bool,
    stun_servers: &[String],
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    if enabled {
        fields.insert(DIRECT_WEBRTC_CAPABILITY.into(), true.into());
        let urls: Vec<String> = stun_servers
            .iter()
            .map(|server| format!("stun:{server}"))
            .collect();
        fields.insert(STUN_SERVERS_CAPABILITY.into(), urls.into());
    }
    fields
}

#[derive(Debug, Clone)]
pub struct WebRtcHostConfig {
    /// `host:port` STUN servers, the list the QUIC direct path uses.
    pub stun_servers: Vec<String>,
    /// Concurrent sessions, from the offer to teardown.
    pub max_sessions: usize,
    /// From the answer to a completed Noise attach on the DataChannel.
    pub handshake_timeout: Duration,
    /// Hard cap on a session's life (D1.8).
    pub session_lifetime: Duration,
    pub gather_budget: Duration,
    /// Addresses to bind ICE sockets on; `None` takes every usable interface address.
    pub bind_ips: Option<Vec<IpAddr>>,
}

impl Default for WebRtcHostConfig {
    fn default() -> Self {
        Self {
            stun_servers: DEFAULT_STUN_SERVERS.map(String::from).to_vec(),
            max_sessions: 8,
            // Matches relay_client::DATA_HANDSHAKE_TIMEOUT.
            handshake_timeout: Duration::from_secs(45),
            session_lifetime: DIRECT_SESSION_LIFETIME,
            gather_budget: ICE_GATHER_BUDGET,
            bind_ips: None,
        }
    }
}

/// The live WebRTC direct sessions of one gateway and their limits.
pub struct WebRtcDirectManager {
    config: WebRtcHostConfig,
    permits: Arc<Semaphore>,
    cancellation_tx: broadcast::Sender<()>,
    /// Live `fxw1|<uuid>` session id -> the attach key of the session that offered it (D1.12).
    sessions: Arc<parking_lot::Mutex<HashMap<String, [u8; 32]>>>,
    live_tx: Arc<watch::Sender<usize>>,
    udp_binds: AtomicUsize,
}

impl Default for WebRtcDirectManager {
    fn default() -> Self {
        Self::new(WebRtcHostConfig::default())
    }
}

impl WebRtcDirectManager {
    pub fn new(config: WebRtcHostConfig) -> Self {
        let (cancellation_tx, _) = broadcast::channel(16);
        Self {
            permits: Arc::new(Semaphore::new(config.max_sessions)),
            config,
            cancellation_tx,
            sessions: Arc::default(),
            live_tx: Arc::new(watch::channel(0).0),
            udp_binds: AtomicUsize::new(0),
        }
    }

    pub fn config(&self) -> &WebRtcHostConfig {
        &self.config
    }

    /// Closes every live session; the host lease watch calls it on revoke or expiry (D1.8).
    pub fn cancel_all(&self) {
        let _ = self.cancellation_tx.send(());
    }

    pub fn subscribe_cancellation(&self) -> broadcast::Receiver<()> {
        self.cancellation_tx.subscribe()
    }

    /// The attach key recorded for a live session id.
    pub fn session_key(&self, session_id: &str) -> Option<[u8; 32]> {
        self.sessions.lock().get(session_id).copied()
    }

    /// The live session count, updated as sessions start and end.
    pub fn subscribe_live(&self) -> watch::Receiver<usize> {
        self.live_tx.subscribe()
    }

    /// UDP sockets ever bound; proves refused offers never touch UDP.
    pub fn udp_binds(&self) -> usize {
        self.udp_binds.load(Ordering::Acquire)
    }

    fn admit(
        &self,
        permit: OwnedSemaphorePermit,
        session_id: String,
        device_key: [u8; 32],
    ) -> SessionSlot {
        self.sessions.lock().insert(session_id.clone(), device_key);
        self.live_tx.send_modify(|live| *live += 1);
        SessionSlot {
            _permit: permit,
            sessions: Arc::clone(&self.sessions),
            live_tx: Arc::clone(&self.live_tx),
            session_id,
        }
    }
}

/// A session's place in its manager: the permit and the session-table entry, released together.
struct SessionSlot {
    _permit: OwnedSemaphorePermit,
    sessions: Arc<parking_lot::Mutex<HashMap<String, [u8; 32]>>>,
    live_tx: Arc<watch::Sender<usize>>,
    session_id: String,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.sessions.lock().remove(&self.session_id);
        self.live_tx.send_modify(|live| *live -= 1);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WebRtcOfferRequest {
    sdp: String,
    /// The client's correlation value for this attempt; validated, not interpreted.
    session_nonce: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRtcOfferReply {
    pub sdp: String,
    pub session_id: String,
}

pub async fn handle_offer_with_context(
    state: Arc<dyn DirectGatewayContext>,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: &[u8],
    enabled: bool,
) -> Response {
    match negotiate(state, peer, headers, body, enabled).await {
        Ok(reply) => ([(header::CACHE_CONTROL, "no-store")], Json(reply)).into_response(),
        Err(refusal) => refusal.into(),
    }
}

async fn negotiate(
    state: Arc<dyn DirectGatewayContext>,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: &[u8],
    enabled: bool,
) -> Result<WebRtcOfferReply, Refusal> {
    // Checked per request, so capabilities a client cached cannot reopen a disabled carrier.
    if !enabled {
        return Err(machine_error(StatusCode::NOT_FOUND, "DIRECT_UNSUPPORTED").into());
    }
    state
        .authenticate_machine_request(headers)
        .await
        .map_err(Refusal::from)?;
    let gateway = state
        .local_gateway_addr()
        .ok_or_else(|| machine_error(StatusCode::SERVICE_UNAVAILABLE, "DIRECT_UNAVAILABLE"))?;
    // Only a gateway connection an authenticated attach session opened carries a device key
    // (D1.12); a plain loopback, LAN bearer or relay `/host/` caller has none.
    let device_key = peer
        .and_then(|peer| state.attach_peers().device_key(peer, gateway))
        .ok_or_else(|| machine_error(StatusCode::FORBIDDEN, "DIRECT_ATTACH_REQUIRED"))?;

    let bad_request = || machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    if body.len() > MAX_WEBRTC_OFFER_BYTES {
        return Err(machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE").into());
    }
    let request: WebRtcOfferRequest = serde_json::from_slice(body).map_err(|_| bad_request())?;
    if !valid_nonce(&request.session_nonce) {
        return Err(bad_request().into());
    }
    let offer = SdpOffer::from_sdp_string(&request.sdp).map_err(|_| bad_request())?;

    let manager = Arc::clone(state.webrtc_direct());
    let suspended = || machine_error(StatusCode::PAYMENT_REQUIRED, "REMOTE_SUSPENDED");
    let lease_required = state.host_lease_required();
    let lease_valid = || {
        state
            .host_lease()
            .get_valid_lease(unix_now_secs())
            .is_some()
    };
    // Lease admission and the cancellation subscription in one synchronous section (D1.8): a
    // revoke from here on reaches this session, and the lease is checked again right before
    // answering, so a revoke during gathering refuses the offer.
    if lease_required && !lease_valid() {
        return Err(suspended().into());
    }
    let mut cancellation = manager.subscribe_cancellation();
    let permit = Arc::clone(&manager.permits)
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;

    let identity = state.load_gateway_identity().await.map_err(Refusal::from)?;
    let attach = load_attach_context(state.as_ref()).await?;
    let prepared = prepare_peer(&manager, offer)
        .await
        .map_err(|error| match error {
            PrepareError::NoInterface => {
                machine_error(StatusCode::SERVICE_UNAVAILABLE, "DIRECT_UNAVAILABLE")
            }
            PrepareError::UdpBlocked => {
                let mut details = serde_json::Map::new();
                details.insert("reason".into(), UDP_BLOCKED_REASON.into());
                machine_error_with_details(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "DIRECT_UNAVAILABLE",
                    UDP_BLOCKED_REASON,
                    details,
                )
            }
            PrepareError::Offer => bad_request(),
        })?;
    let revoked = !matches!(
        cancellation.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    );
    if revoked || (lease_required && !lease_valid()) {
        return Err(suspended().into());
    }

    let session_id = format!("{WEBRTC_SESSION_PREFIX}{}", uuid::Uuid::new_v4());
    let slot = manager.admit(permit, session_id.clone(), device_key);
    let answer = prepared.answer.clone();
    tracing::info!(session = %session_id, "webrtc direct: offer answered");
    ferryx_foundation::task::spawn(run_session(SessionPlan {
        auth: Arc::clone(state.auth_manager()),
        registry: Arc::clone(state.attach_peers()),
        gateway,
        peer: prepared,
        slot,
        cancellation,
        attach,
        machine_id: identity.machine_id,
        session_id: session_id.clone(),
        device_key,
        handshake_timeout: manager.config.handshake_timeout,
        session_lifetime: manager.config.session_lifetime,
    }));
    Ok(WebRtcOfferReply {
        sdp: answer,
        session_id,
    })
}

fn valid_nonce(nonce: &str) -> bool {
    !nonce.is_empty()
        && nonce.len() <= MAX_NONCE_LEN
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'='))
}

struct AttachContext {
    identity: AttachIdentity,
    enrollment_epoch: String,
}

/// The machine's attach identity and enrollment epoch from the directory the gateway runs on,
/// read on a blocking worker as the relay client reads them.
async fn load_attach_context(state: &dyn DirectGatewayContext) -> Result<AttachContext, Refusal> {
    let dir = state.identity_dir();
    ferryx_foundation::blocking::run_blocking(move || {
        let dir = match dir {
            Some(dir) => dir,
            None => ferryx_remote_core::auth::canonical_identity_dir()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?,
        };
        let identity = ferryx_foundation::attach_identity::load_or_generate_attach_identity(&dir)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        let enrollment_epoch = ferryx_remote_core::enroll_client::load_enrollment_record_in(&dir)
            .map(|record| record.enrollment_epoch)
            .unwrap_or_default();
        Ok(AttachContext {
            identity,
            enrollment_epoch,
        })
    })
    .await
    .map_err(|error| {
        tracing::warn!("webrtc direct: attach context unavailable: {error}");
        Refusal::from(machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        ))
    })
}

enum PrepareError {
    NoInterface,
    /// No ICE socket could be bound (reason `udp_blocked`, D1.11).
    UdpBlocked,
    Offer,
}

pub struct IceSocket {
    pub socket: Arc<UdpSocket>,
    pub local: SocketAddr,
}

struct PreparedPeer {
    rtc: DirectRtc,
    sockets: Vec<IceSocket>,
    /// Resolved STUN servers whose late answers the socket readers drop.
    discovery: HashSet<SocketAddr>,
    answer: String,
}

/// Binds the ICE sockets, gathers candidates within the budget and answers the offer.
async fn prepare_peer(
    manager: &WebRtcDirectManager,
    offer: SdpOffer,
) -> Result<PreparedPeer, PrepareError> {
    let config = &manager.config;
    let deadline = tokio::time::Instant::now() + config.gather_budget;
    let ips = match &config.bind_ips {
        Some(ips) => ips.clone(),
        None => interface_ips(deadline).await,
    };
    if ips.is_empty() {
        return Err(PrepareError::NoInterface);
    }
    // UDP is bound here, on an offer, never at startup, so an OS firewall prompt appears only on
    // first direct use (D1.11).
    let sockets = bind_ice_sockets(&ips).await;
    manager.udp_binds.fetch_add(sockets.len(), Ordering::AcqRel);
    if sockets.is_empty() {
        return Err(PrepareError::UdpBlocked);
    }
    let stun_servers = resolve_stun_servers(&config.stun_servers, deadline).await;
    let reflexive = gather_reflexive(&sockets, &stun_servers, deadline).await;

    let mut rtc = DirectRtc::build(
        Rtc::builder().set_local_ice_credentials(random_ice_creds()),
        Instant::now(),
    );
    for ice in &sockets {
        add_candidate(&mut rtc, Candidate::host(ice.local, "udp"));
    }
    for (mapped, base) in reflexive {
        add_candidate(&mut rtc, Candidate::server_reflexive(mapped, base, "udp"));
    }
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|_| PrepareError::Offer)?;
    Ok(PreparedPeer {
        rtc,
        sockets,
        discovery: stun_servers.into_iter().collect(),
        answer: answer.to_sdp_string(),
    })
}

fn add_candidate<E: std::fmt::Debug>(rtc: &mut Rtc, candidate: Result<Candidate, E>) {
    match candidate {
        Ok(candidate) => {
            rtc.add_local_candidate(candidate);
        }
        Err(error) => tracing::debug!("webrtc direct: candidate skipped: {error:?}"),
    }
}

/// Usable interface addresses (no loopback, link-local or multicast), a few per family.
async fn interface_ips(deadline: tokio::time::Instant) -> Vec<IpAddr> {
    let mut usable = list_interface_ips(deadline).await;
    usable.retain(|ip| is_host_candidate_ip(*ip));
    usable.sort();
    usable.dedup();
    let v4 = usable.iter().copied().filter(IpAddr::is_ipv4);
    let v6 = usable.iter().copied().filter(IpAddr::is_ipv6);
    v4.take(MAX_SOCKETS_PER_FAMILY)
        .chain(v6.take(MAX_SOCKETS_PER_FAMILY))
        .collect()
}

/// One socket per address, bound to that address, so every datagram's destination is the
/// host candidate str0m matches it against.
async fn bind_ice_sockets(ips: &[IpAddr]) -> Vec<IceSocket> {
    let mut sockets = Vec::new();
    for ip in ips {
        let bound = UdpSocket::bind(SocketAddr::new(*ip, 0))
            .await
            .and_then(|socket| Ok((socket.local_addr()?, socket)));
        match bound {
            Ok((local, socket)) => sockets.push(IceSocket {
                socket: Arc::new(socket),
                local,
            }),
            Err(error) => tracing::debug!(%ip, "webrtc direct: no ICE socket: {error}"),
        }
    }
    sockets
}

/// One address per STUN server name and family, as the QUIC path resolves them.
async fn resolve_stun_servers(names: &[String], deadline: tokio::time::Instant) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for addrs in resolve_stun_names(names, deadline).await {
        servers.extend(addrs.iter().copied().find(SocketAddr::is_ipv4));
        servers.extend(addrs.iter().copied().find(SocketAddr::is_ipv6));
    }
    servers
}

/// The server-reflexive address of each ICE socket as `(mapped, base)`, asked on that same
/// socket before the peer reads from it (D1.11), so the mapping the STUN server saw is the one
/// the remote peer reaches.
async fn gather_reflexive(
    sockets: &[IceSocket],
    servers: &[SocketAddr],
    deadline: tokio::time::Instant,
) -> Vec<(SocketAddr, SocketAddr)> {
    let v4: Vec<SocketAddr> = servers
        .iter()
        .copied()
        .filter(SocketAddr::is_ipv4)
        .collect();
    let v6: Vec<SocketAddr> = servers
        .iter()
        .copied()
        .filter(SocketAddr::is_ipv6)
        .collect();
    let (v4, v6) = (&v4, &v6);
    let probes = sockets.iter().map(|ice| async move {
        let mapped = if ice.local.is_ipv4() {
            if v4.is_empty() {
                return None;
            }
            tokio::time::timeout_at(deadline, discover_public_endpoint(&ice.socket, v4))
                .await
                .ok()?
                .ok()
                .map(SocketAddr::V4)
        } else {
            if v6.is_empty() {
                return None;
            }
            tokio::time::timeout_at(deadline, discover_public_endpoint_v6(&ice.socket, v6))
                .await
                .ok()?
                .ok()
                .map(SocketAddr::V6)
        };
        mapped
            .filter(|mapped| *mapped != ice.local)
            .map(|mapped| (mapped, ice.local))
    });
    let mut seen = HashSet::new();
    futures_util::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .filter(|(mapped, _)| seen.insert(*mapped))
        .collect()
}

/// ICE credentials from the OS RNG (D1.10); the password is what keeps an off-path sender from
/// passing connectivity checks.
#[doc(hidden)]
pub fn random_ice_creds() -> IceCreds {
    let mut ufrag = [0u8; 12];
    let mut pass = [0u8; 18];
    rand::rngs::OsRng.fill_bytes(&mut ufrag);
    rand::rngs::OsRng.fill_bytes(&mut pass);
    IceCreds {
        ufrag: STANDARD_NO_PAD.encode(ufrag),
        pass: STANDARD_NO_PAD.encode(pass),
    }
}

/// A late answer to candidate discovery on an ICE socket (D1.11): a STUN binding response with
/// the magic cookie, from one of the STUN servers. It never reaches str0m.
#[doc(hidden)]
pub fn is_discovery_response(
    datagram: &[u8],
    source: SocketAddr,
    stun_servers: &HashSet<SocketAddr>,
) -> bool {
    datagram.len() >= 20
        && matches!(
            u16::from_be_bytes([datagram[0], datagram[1]]),
            STUN_BINDING_RESPONSE | STUN_BINDING_ERROR_RESPONSE
        )
        && datagram[4..8] == STUN_MAGIC_COOKIE.to_be_bytes()
        && stun_servers.contains(&source)
}

struct SessionPlan {
    auth: Arc<ferryx_remote_core::auth::AuthManager>,
    registry: Arc<ferryx_remote_core::session_transport::AttachPeerRegistry>,
    gateway: SocketAddr,
    peer: PreparedPeer,
    slot: SessionSlot,
    cancellation: broadcast::Receiver<()>,
    attach: AttachContext,
    machine_id: String,
    session_id: String,
    device_key: [u8; 32],
    handshake_timeout: Duration,
    session_lifetime: Duration,
}

/// One session from its answer to teardown. It ends when the session ends on its own, at the
/// lifetime cap, or on a lease cancellation; the peer then closes cleanly and the permit and the
/// session id are released.
async fn run_session(plan: SessionPlan) {
    let SessionPlan {
        auth,
        registry,
        gateway,
        peer,
        slot,
        mut cancellation,
        attach,
        machine_id,
        session_id,
        device_key,
        handshake_timeout,
        session_lifetime,
    } = plan;
    let mut driver = JoinSet::new();
    let opened = start_driver(&mut driver, peer.rtc, peer.sockets, peer.discovery);
    let served = async {
        let attached = tokio::time::timeout(handshake_timeout, async {
            let stream = opened.await.map_err(|_| AttachError::StreamClosed)?;
            let reads = Arc::clone(&stream.reads);
            let transport = establish_session(
                stream,
                true,
                Some(&attach.identity),
                &machine_id,
                &session_id,
                &attach.enrollment_epoch,
                // The DataChannel's initiator must be the attach session that asked for it, and
                // still be authorized (D1.12).
                move |key: &[u8; 32]| *key == device_key && auth.authorizes_attach_key_bytes(key),
            )
            .await?;
            Ok::<_, AttachError>((transport, reads))
        })
        .await;
        let (secure, reads) = match attached {
            Ok(Ok((SessionTransport::Attached { secure, .. }, reads))) => (secure, reads),
            Ok(Ok((SessionTransport::Plain(_), _))) => return,
            Ok(Err(error)) => {
                tracing::info!(session = %session_id, "webrtc direct: attach refused: {error}");
                return;
            }
            Err(_) => {
                tracing::info!(session = %session_id, "webrtc direct: no attach in time");
                return;
            }
        };
        tracing::info!(session = %session_id, "webrtc direct: attached");
        let session = serve_secure_gateway(secure, move || {
            let registry = Arc::clone(&registry);
            async move { connect_registered_gateway(gateway, device_key, &registry).await }
        });
        match serve_while_reading(&mut driver, &reads, session).await {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                tracing::debug!(session = %session_id, "webrtc direct: session ended: {error}");
            }
            None => {
                tracing::info!(session = %session_id, "webrtc direct: peer gone, session stuck");
            }
        }
    };
    tokio::select! {
        () = served => {}
        () = tokio::time::sleep(session_lifetime) => {
            tracing::info!(session = %session_id, "webrtc direct: lifetime cap reached");
        }
        _ = cancellation.recv() => {
            tracing::info!(session = %session_id, "webrtc direct: closed by the host lease");
        }
    }
    // The session's stream is gone, so the driver sends what was queued and closes the peer.
    let _ = tokio::time::timeout(CLOSE_DRAIN_BUDGET + MAX_TIMER_SLEEP, driver.join_next()).await;
    drop(driver);
    drop(slot);
}

/// Runs `session` to its end, or to `None` once its peer is gone and it has not read for
/// [`CLOSED_READ_BUDGET`]. The driver ends with the peer, and no byte arrives after it.
async fn serve_while_reading<T>(
    driver: &mut JoinSet<()>,
    reads: &Notify,
    session: impl Future<Output = T>,
) -> Option<T> {
    let stuck = async {
        driver.join_next().await;
        while tokio::time::timeout(CLOSED_READ_BUDGET, reads.notified())
            .await
            .is_ok()
        {}
    };
    tokio::select! {
        ended = session => Some(ended),
        () = stuck => None,
    }
}

struct Datagram {
    source: SocketAddr,
    destination: SocketAddr,
    payload: Vec<u8>,
}

/// Starts the driver for `rtc` in `tasks`. The receiver yields the DataChannel's byte stream once
/// it opens and fails if the peer goes away first.
#[doc(hidden)]
pub fn start_driver(
    tasks: &mut JoinSet<()>,
    rtc: DirectRtc,
    sockets: Vec<IceSocket>,
    discovery: HashSet<SocketAddr>,
) -> oneshot::Receiver<DataChannelByteStream> {
    let (opened_tx, opened_rx) = oneshot::channel();
    let driver = Driver::new(rtc, sockets, opened_tx);
    tasks.spawn(ferryx_foundation::task::boxed(
        driver.run(Arc::new(discovery)),
    ));
    opened_rx
}

/// Drives one str0m peer: datagrams, timers and session bytes go in, transmits and events come
/// out. The first reliable ordered DataChannel becomes the session's stream; any other channel
/// is closed (D1.5).
struct Driver {
    rtc: DirectRtc,
    sockets: Vec<IceSocket>,
    opened: Option<oneshot::Sender<DataChannelByteStream>>,
    channel: Option<ChannelId>,
    inbound_tx: Option<mpsc::Sender<Bytes>>,
    /// Takes `pending_in` when the driver ends.
    rest_tx: Option<oneshot::Sender<VecDeque<Bytes>>>,
    outbound_rx: Option<mpsc::Receiver<Bytes>>,
    pending_in: VecDeque<Bytes>,
    /// The [`held_cost`] of everything in `pending_in`.
    pending_in_cost: usize,
    pending_out: Option<Bytes>,
    peer_closed: bool,
    failed: bool,
}

impl Driver {
    fn new(
        rtc: DirectRtc,
        sockets: Vec<IceSocket>,
        opened: oneshot::Sender<DataChannelByteStream>,
    ) -> Self {
        Self {
            rtc,
            sockets,
            opened: Some(opened),
            channel: None,
            inbound_tx: None,
            rest_tx: None,
            outbound_rx: None,
            pending_in: VecDeque::new(),
            pending_in_cost: 0,
            pending_out: None,
            peer_closed: false,
            failed: false,
        }
    }

    async fn run(mut self, discovery: Arc<HashSet<SocketAddr>>) {
        let (net_tx, mut net_rx) = mpsc::channel(NET_QUEUE);
        let mut readers = JoinSet::new();
        for ice in &self.sockets {
            readers.spawn(ferryx_foundation::task::boxed(read_socket(
                Arc::clone(&ice.socket),
                ice.local,
                Arc::clone(&discovery),
                net_tx.clone(),
            )));
        }
        drop(net_tx);
        let mut draining: Option<tokio::time::Instant> = None;
        loop {
            let Some(wake_at) = self.poll_rtc().await else {
                self.failed = true;
                break;
            };
            self.deliver_inbound();
            if self.peer_closed || !self.rtc.is_alive() {
                break;
            }
            let wrote = self.flush_outbound();
            if self.failed {
                break;
            }
            if self.rtc.window.is_holding() && self.inbound_credit() > 0 {
                // Only an input makes str0m look at the held packets again.
                self.handle_timeout();
                continue;
            }
            let now = tokio::time::Instant::now();
            // str0m's timers are std instants; only the remaining delay carries over to tokio's
            // clock, which need not agree with std's (e.g. paused in tests).
            let mut wake_at = now
                + wake_at
                    .saturating_duration_since(Instant::now())
                    .min(MAX_TIMER_SLEEP);
            if let Some(since) = draining {
                let drain_deadline = since + CLOSE_DRAIN_BUDGET;
                if self.drained() || now >= drain_deadline {
                    break;
                }
                wake_at = wake_at.min(drain_deadline);
            }
            if wrote {
                continue;
            }
            tokio::select! {
                // Read whatever the session does: consent checks and acknowledgements arrive here.
                datagram = net_rx.recv() => {
                    match datagram {
                        Some(datagram) => self.receive(datagram),
                        // Every socket reader ended.
                        None => break,
                    }
                }
                chunk = recv_some(&mut self.outbound_rx),
                    if self.pending_out.is_none() && draining.is_none() =>
                {
                    match chunk {
                        Some(chunk) => self.pending_out = Some(chunk),
                        // The session dropped its stream: get the queued bytes acknowledged,
                        // then close.
                        None => draining = Some(tokio::time::Instant::now()),
                    }
                }
                permit = reserve_some(self.inbound_tx.clone()), if !self.pending_in.is_empty() => {
                    match (permit, self.pending_in.pop_front()) {
                        (Some(permit), Some(chunk)) => {
                            self.pending_in_cost -= held_cost(&chunk);
                            permit.send(chunk);
                        }
                        _ => self.drop_inbound(),
                    }
                }
                // The session ended before the DataChannel opened.
                () = opened_closed(&mut self.opened) => break,
                () = tokio::time::sleep_until(wake_at) => self.handle_timeout(),
            }
        }
        if self.rtc.is_alive() && !self.failed {
            // SCTP and DTLS shutdown go out before the sockets close.
            let _ = self.rtc.close();
            let _ = self.poll_rtc().await;
        }
        // What the session has not taken yet was acknowledged, so it goes along with the stream,
        // and the sockets do not wait for the session.
        if let Some(rest_tx) = self.rest_tx.take() {
            let _ = rest_tx.send(std::mem::take(&mut self.pending_in));
        }
        drop(readers);
    }

    /// Runs str0m until it asks for a timer, sending every transmit and handling every event.
    async fn poll_rtc(&mut self) -> Option<Instant> {
        self.rtc.window.set_credit(self.inbound_credit());
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(at)) => return Some(at),
                Ok(Output::Transmit(transmit)) => self.transmit(transmit).await,
                Ok(Output::Event(event)) => self.on_event(event),
                Err(error) => {
                    tracing::debug!("webrtc direct: peer failed: {error}");
                    return None;
                }
            }
        }
    }

    /// How much more the peer may deliver before the session has to read.
    fn inbound_credit(&self) -> usize {
        INBOUND_HIGH_WATER.saturating_sub(self.pending_in_cost)
    }

    async fn transmit(&self, transmit: Transmit) {
        let socket = self
            .sockets
            .iter()
            .find(|ice| ice.local == transmit.source)
            .or_else(|| {
                self.sockets
                    .iter()
                    .find(|ice| ice.local.is_ipv4() == transmit.destination.is_ipv4())
            });
        if let Some(ice) = socket {
            if let Err(error) = ice
                .socket
                .send_to(&transmit.contents, transmit.destination)
                .await
            {
                tracing::trace!(to = %transmit.destination, "webrtc direct: send failed: {error}");
            }
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::ChannelOpen(id, _) => self.on_channel_open(id),
            // An empty message adds nothing to a byte stream, and after `drop_inbound` nobody is
            // left to read any.
            Event::ChannelData(data)
                if Some(data.id) == self.channel
                    && self.inbound_tx.is_some()
                    && !data.data.is_empty() =>
            {
                let message = Bytes::from(data.data);
                self.pending_in_cost += held_cost(&message);
                self.pending_in.push_back(message);
            }
            Event::ChannelClose(id) if Some(id) == self.channel => self.peer_closed = true,
            // The remote DTLS connection or SCTP association closed.
            Event::Closed => self.peer_closed = true,
            // Consent freshness failed; this carrier never restarts ICE.
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                self.peer_closed = true;
            }
            _ => {}
        }
    }

    fn on_channel_open(&mut self, id: ChannelId) {
        let reliable_ordered = self.rtc.channel(id).is_some_and(|channel| {
            channel
                .config()
                .is_some_and(|config| config.ordered && config.reliability == Reliability::Reliable)
        });
        let opened = match self.opened.take() {
            Some(opened) if reliable_ordered && self.channel.is_none() => opened,
            other => {
                self.opened = other;
                self.rtc.direct_api().close_data_channel(id);
                return;
            }
        };
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
        let (rest_tx, rest_rx) = oneshot::channel();
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE);
        let stream = DataChannelByteStream {
            inbound: inbound_rx,
            rest_rx: Some(rest_rx),
            rest: VecDeque::new(),
            reads: Arc::default(),
            read_buf: Bytes::new(),
            outbound: PollSender::new(outbound_tx),
        };
        if opened.send(stream).is_err() {
            self.failed = true;
            return;
        }
        self.channel = Some(id);
        self.inbound_tx = Some(inbound_tx);
        self.rest_tx = Some(rest_tx);
        self.outbound_rx = Some(outbound_rx);
    }

    fn receive(&mut self, datagram: Datagram) {
        let Ok(receive) = Receive::new(
            Protocol::Udp,
            datagram.source,
            datagram.destination,
            &datagram.payload,
        ) else {
            return;
        };
        let input = Input::Receive(Instant::now(), receive);
        if self.rtc.accepts(&input) {
            if let Err(error) = self.rtc.handle_input(input) {
                tracing::debug!("webrtc direct: input refused: {error}");
                self.failed = true;
            }
        }
    }

    fn handle_timeout(&mut self) {
        if let Err(error) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
            tracing::debug!("webrtc direct: timer failed: {error}");
            self.failed = true;
        }
    }

    /// Hands queued peer messages to the session without waiting.
    fn deliver_inbound(&mut self) {
        let Some(inbound_tx) = &self.inbound_tx else {
            return;
        };
        while let Some(chunk) = self.pending_in.pop_front() {
            let cost = held_cost(&chunk);
            match inbound_tx.try_send(chunk) {
                Ok(()) => self.pending_in_cost -= cost,
                Err(mpsc::error::TrySendError::Full(chunk)) => {
                    self.pending_in.push_front(chunk);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.drop_inbound();
                    return;
                }
            }
        }
    }

    /// The session stopped reading: nothing more is held for it.
    fn drop_inbound(&mut self) {
        self.inbound_tx = None;
        self.pending_in.clear();
        self.pending_in_cost = 0;
    }

    /// Writes queued session bytes into the channel while SCTP has room; true if any moved.
    fn flush_outbound(&mut self) -> bool {
        let Some(id) = self.channel else {
            return false;
        };
        let mut wrote = false;
        while let Some(chunk) = self.pending_out.take() {
            let Some(mut channel) = self.rtc.channel(id) else {
                self.failed = true;
                break;
            };
            match channel.write(true, &chunk) {
                Ok(true) => {
                    wrote = true;
                    self.pending_out = self.outbound_rx.as_mut().and_then(|rx| rx.try_recv().ok());
                }
                // SCTP's send buffer is full; acknowledgements free it.
                Ok(false) => {
                    self.pending_out = Some(chunk);
                    break;
                }
                Err(error) => {
                    tracing::debug!("webrtc direct: channel write failed: {error}");
                    self.failed = true;
                    break;
                }
            }
        }
        wrote
    }

    /// Everything the session wrote has been acknowledged by the peer.
    fn drained(&mut self) -> bool {
        self.pending_out.is_none()
            && self.channel.is_none_or(|id| {
                self.rtc
                    .channel(id)
                    .is_none_or(|mut channel| channel.buffered_amount() == 0)
            })
    }
}

fn held_cost(message: &Bytes) -> usize {
    message.len() + MESSAGE_OVERHEAD
}

async fn recv_some(rx: &mut Option<mpsc::Receiver<Bytes>>) -> Option<Bytes> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn reserve_some(tx: Option<mpsc::Sender<Bytes>>) -> Option<mpsc::OwnedPermit<Bytes>> {
    match tx {
        Some(tx) => tx.reserve_owned().await.ok(),
        None => std::future::pending().await,
    }
}

async fn opened_closed(opened: &mut Option<oneshot::Sender<DataChannelByteStream>>) {
    match opened {
        Some(opened) => opened.closed().await,
        None => std::future::pending().await,
    }
}

/// Feeds one ICE socket's datagrams to the driver. Late STUN discovery answers share the socket
/// (D1.11) and are dropped here, before str0m sees them.
async fn read_socket(
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    discovery: Arc<HashSet<SocketAddr>>,
    datagrams: mpsc::Sender<Datagram>,
) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((len, source)) => {
                if is_discovery_response(&buf[..len], source, &discovery) {
                    continue;
                }
                let datagram = Datagram {
                    source,
                    destination: local,
                    payload: buf[..len].to_vec(),
                };
                if datagrams.send(datagram).await.is_err() {
                    return;
                }
            }
            Err(error) if is_transient_recv_error(&error) => {}
            Err(error) => {
                tracing::debug!(%local, "webrtc direct: socket receive failed: {error}");
                return;
            }
        }
    }
}

/// The session's DataChannel as a byte stream (D1.5). Reads yield the peer's messages in order;
/// writes are cut into messages of at most [`DATA_CHANNEL_CHUNK`] bytes. Both directions are
/// bounded queues whose other ends belong to the driver.
pub struct DataChannelByteStream {
    inbound: mpsc::Receiver<Bytes>,
    /// What the driver still held when it ended; it follows everything in `inbound`.
    rest_rx: Option<oneshot::Receiver<VecDeque<Bytes>>>,
    rest: VecDeque<Bytes>,
    /// Notified by every read that yields bytes.
    reads: Arc<Notify>,
    read_buf: Bytes,
    outbound: PollSender<Bytes>,
}

impl AsyncRead for DataChannelByteStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.read_buf.is_empty() {
            if let Some(chunk) = this.rest.pop_front() {
                this.read_buf = chunk;
            } else if let Some(chunk) = ready!(this.inbound.poll_recv(cx)) {
                this.read_buf = chunk;
            } else if let Some(mut rest_rx) = this.rest_rx.take() {
                // The driver sends this before it lets go of `inbound`.
                this.rest = rest_rx.try_recv().unwrap_or_default();
            } else {
                return Poll::Ready(Ok(()));
            }
        }
        let len = this.read_buf.len().min(buf.remaining());
        buf.put_slice(&this.read_buf.split_to(len));
        this.reads.notify_one();
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for DataChannelByteStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        let closed = || io::Error::from(io::ErrorKind::BrokenPipe);
        ready!(this.outbound.poll_reserve(cx)).map_err(|_| closed())?;
        let len = data.len().min(DATA_CHANNEL_CHUNK);
        this.outbound
            .send_item(Bytes::copy_from_slice(&data[..len]))
            .map_err(|_| closed())?;
        Poll::Ready(Ok(len))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// A DataChannel has no half-close: shutting down ends the session's sending side, and the
    /// driver closes the peer once the queued bytes are acknowledged.
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().outbound.close();
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[path = "webrtc_direct_tests.rs"]
mod tests;
