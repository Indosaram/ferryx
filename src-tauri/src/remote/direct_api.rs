//! Host side of `POST /api/v1/direct/offer`: answer a signed direct (P2P) offer,
//! then punch, accept one pinned QUIC connection and bridge it to the local gateway.
//!
//! Order is load-bearing: bearer auth, Machine+Control scope, identity, structural
//! and replay checks, independent trust lookup and signature verification all run
//! BEFORE any DNS or UDP work. The answer is returned before punching starts, since
//! the client cannot punch until it holds the answer.
use super::server::{authenticate_machine_request, load_gateway_identity, machine_error, Refusal};
use crate::paired_host::direct::{
    bind_v6_socket, gather_candidates, generate_ephemeral_cert, symmetric_nat_skip,
    DirectConnectionAnswer, NatClass, CANDIDATE_GATHER_BUDGET,
};
use crate::paired_host::direct_connect::{DIRECT_CAPACITY_CODE, DIRECT_SYMMETRIC_NAT_CODE};
use crate::paired_host::direct_metrics::{DirectFailureReason, DirectSide};
use crate::paired_host::direct_trust::{trusted_key, DirectTrustStore};
use crate::paired_host::direct_wire::{
    answer_session_id, check_offer_at, check_offer_v2_at, offer_v2_enabled, unix_now_ms,
    DirectAnswerEnvelope, DirectAnswerEnvelopeV2, DirectAnswerV2, DirectOfferEnvelope,
    DirectOfferEnvelopeV2, WireError, DIRECT_NAT_CLASS_CAPABILITY, DIRECT_OFFER_V2_CAPABILITY,
    MAX_DIRECT_BODY_BYTES,
};
use crate::remote::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};
use crate::remote::state::RemoteGatewayState;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[path = "direct_host_task.rs"]
mod host_task;

/// Secondary bound on a v2 direct session (D1.8), the relay's one-hour session cap.
pub const DIRECT_SESSION_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// This host's NAT class from its latest v2 candidate gathering; `Unknown` until the first v2
/// offer, so UDP is never touched at startup and an unmeasured host is never skipped.
static HOST_NAT_CLASS: AtomicU8 = AtomicU8::new(0);

pub(crate) fn host_nat_class() -> NatClass {
    match HOST_NAT_CLASS.load(Ordering::Acquire) {
        1 => NatClass::EndpointIndependent,
        2 => NatClass::EndpointDependent,
        _ => NatClass::Unknown,
    }
}

fn record_host_nat_class(class: NatClass) {
    let encoded = match class {
        NatClass::Unknown => 0,
        NatClass::EndpointIndependent => 1,
        NatClass::EndpointDependent => 2,
    };
    HOST_NAT_CLASS.store(encoded, Ordering::Release);
}

/// The direct-offer fields `/api/v1/capabilities` adds for a machine peer with Control: nothing
/// while the v2 kill switch is off, so such a client keeps sending v1.
pub(crate) fn direct_capability_fields(
    v2_enabled: bool,
    nat_class: NatClass,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    if v2_enabled {
        fields.insert(DIRECT_OFFER_V2_CAPABILITY.into(), true.into());
        fields.insert(
            DIRECT_NAT_CLASS_CAPABILITY.into(),
            nat_class.as_str().into(),
        );
    }
    fields
}

/// A structurally decoded offer of either wire version.
enum Offer {
    V1(DirectOfferEnvelope),
    V2(DirectOfferEnvelopeV2),
}

/// The answer in the offer's own version.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum DirectAnswerReply {
    V1(DirectAnswerEnvelope),
    V2(DirectAnswerEnvelopeV2),
}

#[derive(Debug, Clone)]
pub struct DirectHostConfig {
    /// `host:port` STUN servers (non-443), resolved only after the offer verifies.
    pub stun_servers: Vec<String>,
    /// Budget for DNS + STUN before the answer is sent.
    pub stun_deadline: Duration,
    /// Budget for punch + QUIC accept after the answer is sent.
    pub connect_deadline: Duration,
    /// Concurrent negotiations plus live bridged connections.
    pub max_sessions: usize,
    /// Replay-window clock; injectable for tests.
    pub now_ms: fn() -> u64,
    /// Operator-pinned account public key used to verify account peer records on a trust miss.
    /// `None` disables account auto-trust (no key pinned, or `FERRYX_DIRECT_AUTO_TRUST=0`).
    pub auto_trust_account_key: Option<String>,
    /// How long a failed account attestation for one source machine is remembered.
    pub auto_trust_negative_ttl: Duration,
    /// Lifetime cap of a v2 session ([`DIRECT_SESSION_LIFETIME`]); injectable for tests.
    pub session_lifetime: Duration,
    /// The v2 kill switch, read per offer (`FERRYX_DIRECT_OFFER_V2`); injectable for tests.
    pub offer_v2: fn() -> bool,
}

impl Default for DirectHostConfig {
    fn default() -> Self {
        Self {
            stun_servers: crate::paired_host::direct_connect::DEFAULT_STUN_SERVERS
                .map(String::from)
                .to_vec(),
            stun_deadline: Duration::from_secs(3),
            connect_deadline: Duration::from_secs(3),
            max_sessions: 8,
            now_ms: unix_now_ms,
            auto_trust_account_key: crate::paired_host::direct_trust::auto_trust_enabled()
                .then(crate::remote::direct_lease::pinned_account_public_key)
                .flatten(),
            auto_trust_negative_ttl: Duration::from_secs(60),
            session_lifetime: DIRECT_SESSION_LIFETIME,
            offer_v2: offer_v2_enabled,
        }
    }
}

/// Upper bound on remembered attestation misses; expired entries are pruned first.
const MAX_AUTO_TRUST_MISSES: usize = 1024;

/// Owns every host direct task. Dropping it aborts the JoinSet, which drops each
/// task's UDP socket, QUIC endpoint and bridge.
pub struct DirectHostManager {
    config: DirectHostConfig,
    permits: Arc<Semaphore>,
    tasks: parking_lot::Mutex<JoinSet<()>>,
    udp_binds: AtomicUsize,
    cancellation_tx: tokio::sync::broadcast::Sender<()>,
    /// Source machine id -> time of the last failed (or in-flight) account attestation.
    auto_trust_misses: parking_lot::Mutex<std::collections::HashMap<String, Instant>>,
    auto_trust_fetches: AtomicUsize,
}

impl DirectHostManager {
    pub fn new(config: DirectHostConfig) -> Self {
        let (cancellation_tx, _) = tokio::sync::broadcast::channel(16);
        Self {
            permits: Arc::new(Semaphore::new(config.max_sessions)),
            config,
            tasks: parking_lot::Mutex::new(JoinSet::new()),
            udp_binds: AtomicUsize::new(0),
            cancellation_tx,
            auto_trust_misses: parking_lot::Mutex::new(std::collections::HashMap::new()),
            auto_trust_fetches: AtomicUsize::new(0),
        }
    }

    /// Cancel all active account-gated bridges immediately (e.g. on lease expiry or 402).
    pub fn cancel_account_bridges(&self) {
        let _ = self.cancellation_tx.send(());
    }

    /// Subscribe to cancellation signal for account-gated bridges.
    pub fn subscribe_cancellation(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.cancellation_tx.subscribe()
    }

    /// UDP sockets ever bound; proves rejected offers never touch UDP.
    pub fn udp_binds(&self) -> usize {
        self.udp_binds.load(Ordering::Acquire)
    }

    pub fn active_tasks(&self) -> usize {
        let mut tasks = self.tasks.lock();
        while tasks.try_join_next().is_some() {}
        tasks.len()
    }

    /// Account peer-record fetches ever started; proves the negative cache bounds them.
    pub fn auto_trust_fetches(&self) -> usize {
        self.auto_trust_fetches.load(Ordering::Acquire)
    }

    /// Claims the right to attest `source` now. `false` while a recent miss (or an in-flight
    /// attempt) for the same source is remembered, so a flood of offers cannot hammer the account.
    fn claim_auto_trust(&self, source: &str, now: Instant) -> bool {
        let ttl = self.config.auto_trust_negative_ttl;
        let mut misses = self.auto_trust_misses.lock();
        if misses
            .get(source)
            .is_some_and(|at| now.duration_since(*at) < ttl)
        {
            return false;
        }
        if misses.len() >= MAX_AUTO_TRUST_MISSES {
            misses.retain(|_, at| now.duration_since(*at) < ttl);
            if misses.len() >= MAX_AUTO_TRUST_MISSES {
                return false;
            }
        }
        misses.insert(source.to_owned(), now);
        true
    }

    fn clear_auto_trust_miss(&self, source: &str) {
        self.auto_trust_misses.lock().remove(source);
    }
}

/// The process-wide host manager. Shared as an `Arc` so the lease cancellation watch can hold it
/// for the lifetime of the process.
pub(crate) fn global_manager() -> Arc<DirectHostManager> {
    static MANAGER: OnceLock<Arc<DirectHostManager>> = OnceLock::new();
    Arc::clone(
        MANAGER.get_or_init(|| Arc::new(DirectHostManager::new(DirectHostConfig::default()))),
    )
}

/// Account-lease wiring for the direct path, started once by the remote-server startup.
///
/// The renewal loop acquires the first lease immediately and refreshes it every
/// [`crate::remote::direct_lease::DEFAULT_RENEWAL_INTERVAL`]; the cancellation watch turns a
/// revocation or a real expiry into a stop for every live account-gated bridge, and those bridges
/// release their permits as they end. Non-account hosts pass
/// [`crate::remote::direct_lease::HostLeaseWiring::none`] and start nothing here, so LAN,
/// static-token and selfhost direct trust paths are untouched.
pub(crate) fn start_account_lease_gate(
    state: &Arc<RemoteGatewayState>,
    manager: Arc<DirectHostManager>,
    wiring: crate::remote::direct_lease::HostLeaseWiring,
) {
    if !state.begin_host_lease_wiring() {
        return;
    }
    state.set_host_lease_required(wiring.required);

    let Some(context) = wiring.context else {
        if wiring.required {
            tracing::warn!(
                "account-enrolled host has no verifiable lease pin ({}); direct offers stay \
                 refused until the account public key is configured",
                crate::remote::direct_lease::ACCOUNT_PUBLIC_KEY_ENV
            );
        }
        return;
    };

    crate::remote::direct_lease::spawn_lease_cancellation_watch(
        Arc::clone(&state.host_lease),
        Arc::clone(&context.now_fn),
        lease_cancel_callback(manager, Arc::clone(&state.webrtc_direct)),
    );

    let lease_state = Arc::clone(&state.host_lease);
    ferryx_foundation::task::spawn(async move {
        crate::remote::direct_lease::run_host_lease_renewal(lease_state, context).await
    });
}

/// What the lease cancellation watch runs on a revoke or a real expiry: every account-gated QUIC
/// bridge and every WebRTC direct session stops (D1.8). The watch is the `Notify`'s only waiter,
/// so both managers hear it through their own broadcast and nothing else awaits the `Notify`.
pub(crate) fn lease_cancel_callback(
    quic: Arc<DirectHostManager>,
    webrtc: Arc<crate::remote::webrtc_direct::WebRtcDirectManager>,
) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        quic.cancel_account_bridges();
        webrtc.cancel_all();
    })
}

pub(super) async fn direct_offer_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let manager = global_manager();
    handle_offer(state, &headers, &body, &manager).await
}

/// Loopback gateway listener the bridge dials; never a remote-supplied address.
pub(super) fn local_gateway_addr(state: &RemoteGatewayState) -> Option<SocketAddr> {
    let bound = state.bound_address.read().clone()?;
    let addr: SocketAddr = bound.parse().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0).then_some(addr)
}

/// Token validation may persist auth state, so it runs on a blocking worker.
async fn authorize(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Refusal> {
    let (state, headers) = (Arc::clone(state), headers.clone());
    let device = ferryx_foundation::blocking::run_blocking(move || {
        Ok(authenticate_machine_request(&state, &headers).map_err(|response| *response))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })??;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(machine_error(StatusCode::FORBIDDEN, "FORBIDDEN").into());
    }
    Ok(device)
}

pub async fn handle_offer(
    state: Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    body: &[u8],
    manager: &DirectHostManager,
) -> Response {
    match negotiate(state, headers, body, manager).await {
        Ok(answer) => ([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response(),
        Err(response) => response.into(),
    }
}

async fn negotiate(
    state: Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    body: &[u8],
    manager: &DirectHostManager,
) -> Result<DirectAnswerReply, Refusal> {
    authorize(&state, headers).await?;
    let bad_request = || machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    if body.len() > MAX_DIRECT_BODY_BYTES {
        return Err(machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE").into());
    }
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| bad_request())?;
    // Unknown versions, and v2 while its kill switch is off, simply get no direct path.
    let offer = match value.get("version").and_then(serde_json::Value::as_u64) {
        Some(1) => Offer::V1(serde_json::from_value(value).map_err(|_| bad_request())?),
        Some(2) if (manager.config.offer_v2)() => {
            Offer::V2(serde_json::from_value(value).map_err(|_| bad_request())?)
        }
        _ => return Err(machine_error(StatusCode::NOT_FOUND, "DIRECT_UNSUPPORTED").into()),
    };

    let identity = load_gateway_identity(Arc::clone(&state)).await?;
    let forbidden = |code| machine_error(StatusCode::FORBIDDEN, code);
    let now_ms = (manager.config.now_ms)();
    let checked = match &offer {
        Offer::V1(envelope) => check_offer_at(envelope, &identity.machine_id, now_ms),
        Offer::V2(envelope) => check_offer_v2_at(envelope, &identity.machine_id, now_ms),
    };
    let source = match checked {
        Ok(source) => source,
        Err(WireError::Malformed) => return Err(bad_request().into()),
        Err(WireError::WrongTarget) => return Err(forbidden("DIRECT_WRONG_TARGET").into()),
        Err(WireError::Expired) => return Err(forbidden("DIRECT_OFFER_EXPIRED").into()),
        Err(WireError::BadSignature) => return Err(forbidden("DIRECT_BAD_SIGNATURE").into()),
    };
    let metrics = &crate::paired_host::direct_metrics::GLOBAL_DIRECT_METRICS;
    match answer_offer(state, headers, offer, identity, source.clone(), manager).await {
        Ok(answer) => {
            metrics.record_attempt(DirectSide::Host, &source);
            metrics.record_success(DirectSide::Host, &source);
            Ok(answer)
        }
        Err(refusal) => {
            let response = Response::from(refusal);
            let reason = DirectFailureReason::from_offer_status(response.status().as_u16());
            // A symmetric-NAT refusal is a predicted outcome, not a failed attempt (D1.14, M5).
            if reason == DirectFailureReason::SymmetricNat {
                metrics.record_skip(DirectSide::Host, &source, reason);
            } else {
                metrics.record_attempt(DirectSide::Host, &source);
                metrics.record_failure(DirectSide::Host, &source, reason);
            }
            Err(response.into())
        }
    }
}

/// The rest of [`negotiate`] once the offer is structurally valid and names its source, so
/// every outcome from here on is counted against that peer.
async fn answer_offer(
    state: Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    offer: Offer,
    identity: crate::remote::auth::MachineIdentity,
    source: String,
    manager: &DirectHostManager,
) -> Result<DirectAnswerReply, Refusal> {
    let forbidden = |code| machine_error(StatusCode::FORBIDDEN, code);
    // Trust comes only from the local store; nothing the relay forwards can add it.
    let unavailable = || machine_error(StatusCode::SERVICE_UNAVAILABLE, "DIRECT_UNAVAILABLE");
    let suspended = || machine_error(StatusCode::PAYMENT_REQUIRED, "REMOTE_SUSPENDED");
    let store_dir = match &state.identity_dir {
        Some(dir) => dir.clone(),
        None => crate::remote::auth::canonical_identity_dir().map_err(|_| unavailable())?,
    };
    // Whether this host is account-enrolled is decided once at startup off the reactor; the
    // reactor must not stat the identity dir on every offer.
    let host_lease_required = state.host_lease_required();
    let lease_valid = || {
        let now_secs = (manager.config.now_ms)() / 1000;
        state.host_lease.get_valid_lease(now_secs).is_some()
    };

    // Lease check and cancellation subscription in one synchronous section: a revoke from here
    // on reaches this session's receiver, and the lease is re-checked right before answering, so
    // a revoke during STUN or candidate gathering refuses the offer (TOCTOU, D1.8).
    let cancellation = if host_lease_required {
        if !lease_valid() {
            return Err(suspended().into());
        }
        Some(manager.subscribe_cancellation())
    } else {
        None
    };

    let key = match trusted_key(DirectTrustStore::at(&store_dir), source.clone()).await {
        Some(key) => key,
        None => account_auto_trust(&state, manager, &store_dir, &identity, &source)
            .await
            .ok_or_else(|| forbidden("DIRECT_UNTRUSTED"))?,
    };
    let verified = match &offer {
        Offer::V1(envelope) => envelope.offer.verify(&key).is_ok(),
        Offer::V2(envelope) => envelope.offer.verify(&key).is_ok(),
    };
    if !verified {
        return Err(forbidden("DIRECT_BAD_SIGNATURE").into());
    }

    let gateway = local_gateway_addr(&state).ok_or_else(unavailable)?;
    let seed: [u8; 32] = STANDARD
        .decode(&identity.private_key)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(unavailable)?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let permit = Arc::clone(&manager.permits)
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, DIRECT_CAPACITY_CODE))?;

    manager.udp_binds.fetch_add(1, Ordering::AcqRel);
    let socket = crate::paired_host::direct::bind_direct_socket(
        crate::paired_host::direct::preferred_local_port(),
    )
    .await
    .map_err(|_| unavailable())?;
    let stun_failed = || machine_error(StatusCode::SERVICE_UNAVAILABLE, "DIRECT_STUN_FAILED");
    let cert = generate_ephemeral_cert().map_err(|_| unavailable())?;
    let nonce: [u8; 32] = rand::random();
    let (reply, peer, sockets, lifetime) = match offer {
        Offer::V1(envelope) => {
            let public_endpoint = tokio::time::timeout(
                manager.config.stun_deadline,
                host_task::discover(&socket, &manager.config.stun_servers),
            )
            .await
            .ok()
            .flatten()
            .ok_or_else(stun_failed)?;
            let answer = DirectConnectionAnswer::new(
                answer_session_id(&envelope.offer),
                public_endpoint,
                cert.cert_der.clone(),
                nonce,
                &signing_key,
            );
            (
                DirectAnswerReply::V1(DirectAnswerEnvelope { version: 1, answer }),
                host_task::PeerOffer::from(envelope.offer),
                vec![socket],
                None,
            )
        }
        Offer::V2(envelope) => {
            let socket_v6 = bind_v6_socket().await;
            let gathered = gather_candidates(
                &socket,
                socket_v6.as_ref(),
                &manager.config.stun_servers,
                CANDIDATE_GATHER_BUDGET.min(manager.config.stun_deadline),
            )
            .await;
            record_host_nat_class(gathered.nat_class);
            // The same one rule as the client (D1.14): only a pair whose both ends map per
            // destination is refused; the client skips it already when it saw this class.
            if symmetric_nat_skip(envelope.offer.nat_class, gathered.nat_class) {
                return Err(machine_error(StatusCode::CONFLICT, DIRECT_SYMMETRIC_NAT_CODE).into());
            }
            if gathered.candidates.is_empty() {
                return Err(stun_failed().into());
            }
            let answer = DirectAnswerV2::new_at(
                &envelope.offer,
                gathered.candidates,
                cert.cert_der.clone(),
                nonce,
                (manager.config.now_ms)(),
                gathered.nat_class,
                &signing_key,
            );
            (
                DirectAnswerReply::V2(DirectAnswerEnvelopeV2 { version: 2, answer }),
                host_task::PeerOffer::from(envelope.offer),
                std::iter::once(socket).chain(socket_v6).collect(),
                Some(manager.config.session_lifetime),
            )
        }
    };
    // A token revoked during STUN must not start a punch task.
    authorize(&state, headers).await?;
    if host_lease_required && !lease_valid() {
        return Err(suspended().into());
    }

    // The task is spawned, never awaited: the answer must reach the client first.
    let job = host_task::HostJob {
        sockets,
        cert,
        local_nonce: nonce,
        peer,
        gateway,
        deadline: manager.config.connect_deadline,
        cancellation,
        datagram_peers: Some(Arc::clone(&state.direct_datagram_peers)),
        lifetime,
    };
    let mut tasks = manager.tasks.lock();
    while tasks.try_join_next().is_some() {}
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        let _permit = permit;
        job.run().await;
    }));
    Ok(reply)
}

/// Host-side account auto-trust for a client with no local pin.
///
/// Only an account-gated host holding a valid lease attempts it, and only a record whose
/// `ownerKey` equals that lease's owner is pinned: a machine of another owner never becomes
/// trusted. A manual pin is never consulted here (the caller only gets here on a miss) and
/// `provision_from_account` refuses to override one or a revoked id. Bounded by the attestation
/// timeout, rate-limited per source by the manager's negative cache; every failure is `None`.
async fn account_auto_trust(
    state: &Arc<RemoteGatewayState>,
    manager: &DirectHostManager,
    store_dir: &std::path::Path,
    identity: &crate::remote::auth::MachineIdentity,
    source: &str,
) -> Option<ed25519_dalek::VerifyingKey> {
    if !crate::paired_host::direct_trust::auto_trust_enabled() || !state.host_lease_required() {
        return None;
    }
    let account_public_key = match manager.config.auto_trust_account_key.clone() {
        Some(key) => key,
        None => {
            let dir = store_dir.to_path_buf();
            ferryx_foundation::blocking::run_blocking(move || {
                Ok(crate::remote::direct_lease::pinned_account_public_key_in(
                    Some(&dir),
                ))
            })
            .await
            .ok()
            .flatten()?
        }
    };
    let account_public_key = account_public_key.as_str();
    let lease = state
        .host_lease
        .get_valid_lease((manager.config.now_ms)() / 1000)?;
    if !manager.claim_auto_trust(source, Instant::now()) {
        tracing::debug!(
            source,
            "account direct trust recently failed; not retrying yet"
        );
        return None;
    }
    let enrollment_dir = store_dir.to_path_buf();
    let enrollment = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::remote::direct_lease::load_host_enrollment(Some(
            &enrollment_dir,
        )))
    })
    .await
    .ok()
    .flatten()?;
    manager.auto_trust_fetches.fetch_add(1, Ordering::AcqRel);
    let http = crate::paired_host::direct_autotrust::account_http();
    let attestor = crate::paired_host::direct_autotrust::Attestor {
        http: &http,
        account_origin: &enrollment.account_origin,
        own: identity,
        account_public_key,
    };
    match crate::paired_host::direct_autotrust::attest_and_pin(
        DirectTrustStore::at(store_dir),
        &attestor,
        source,
        Some(&lease.owner_key),
        crate::remote::direct_lease::unix_now_secs(),
    )
    .await
    {
        Ok(key) => {
            manager.clear_auto_trust_miss(source);
            tracing::info!(source, "direct trust pinned from account record");
            Some(key)
        }
        Err(error) => {
            tracing::info!(source, %error, "account direct trust refused; staying on relay");
            None
        }
    }
}

#[cfg(test)]
#[path = "direct_api_tests.rs"]
mod tests;
