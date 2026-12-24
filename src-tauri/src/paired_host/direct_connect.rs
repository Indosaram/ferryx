//! Client-side direct (STUN + punched QUIC) negotiation and background retry.
//!
//! Security: the relay only carries the signed offer/answer and is untrusted. The
//! answer must verify against the independently provisioned host key, and the
//! resulting QUIC connection is exposed only on a loopback listener, so the host
//! still enforces machine bearer auth on every request.

use std::collections::HashMap;
use std::future::Future;
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ed25519_dalek::{SigningKey, VerifyingKey};
use parking_lot::Mutex;
use serde::Serialize;
use url::Url;

use crate::remote::relay_mux::RelayMuxClient;

use super::direct::bridge::bridge_tcp_listener_to_quic;
use super::direct::candidates::{
    bind_v6_socket, gather_candidates, punch_and_handshake, HandshakePlan, HandshakeSide,
    CANDIDATE_GATHER_BUDGET,
};
use super::direct::cert::generate_ephemeral_cert;
use super::direct::datagram::{spawn_datagram_reader, DatagramMux};
use super::direct::offer::{DirectConnectionOffer, DirectRole};
use super::direct::punch::execute_nonce_punch;
use super::direct::quic::{create_quic_endpoint, spawn_liveness_watch};
use super::direct::stun::{
    discover_public_endpoint, probe_nat_mapping, resolve_stun_names, symmetric_nat_skip, NatClass,
    NAT_PROBE_TIMEOUT,
};
use super::direct_metrics::{DirectFailureReason, DirectSide};
use super::direct_route::{
    network_epoch, sleep_unless_network_changed, DirectGuard, DirectRoutes, RETRY_BASE,
};
use super::direct_wire::{
    check_answer, check_answer_v2, offer_session_id, offer_v2_enabled, unix_now_ms,
    DirectAnswerEnvelope, DirectAnswerEnvelopeV2, DirectOfferEnvelope, DirectOfferEnvelopeV2,
    DirectOfferV2, DIRECT_OFFER_PATH, MAX_DIRECT_BODY_BYTES,
};
use super::inventory::{CredentialLease, HostAttach, HostView};
use super::relay_mux::{live_relay_client, slower_than_relay};
use super::secure_http::{shared_request, HttpResponse, SecureTarget, CLIENT_BUILD};
use crate::remote::relay_server::SessionKind;

/// Whole negotiation budget: STUN, offer round trip, punch and QUIC handshake.
pub const DIRECT_ATTEMPT_BUDGET: Duration = Duration::from_secs(3);
const PUNCH_BUDGET: Duration = Duration::from_millis(1200);
const QUIC_SERVER_NAME: &str = "ferryx-direct";
/// Budget for reading the host's capabilities before choosing the offer version.
const CAPABILITIES_BUDGET: Duration = Duration::from_millis(1000);
/// Largest capabilities document read while choosing the offer version.
const MAX_CAPABILITIES_BYTES: usize = 64 * 1024;
/// Machine error code of a v2 offer the host refused because both ends are symmetric NAT.
pub const DIRECT_SYMMETRIC_NAT_CODE: &str = "DIRECT_SYMMETRIC_NAT";
/// Machine error code of an offer the host refused because its direct session pool is full.
pub const DIRECT_CAPACITY_CODE: &str = "CAPACITY_EXCEEDED";
pub const DEFAULT_STUN_SERVERS: [&str; 2] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"];
/// How long a STUN server name may take to resolve.
const STUN_DNS_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DirectConnectError {
    #[error("host does not offer direct connections")]
    Unsupported,
    #[error("direct answer failed verification")]
    Untrusted,
    #[error("direct transport failed: {0}")]
    Transport(String),
    /// Both ends map UDP per destination, so neither published endpoint is the one the other
    /// side will see. Skipped without a punch (D1.14); not a fault of either host.
    #[error("both ends are behind endpoint-dependent (symmetric) NAT; staying on relay")]
    SymmetricNat,
    /// The host answered 429 `CAPACITY_EXCEEDED`: every direct session slot is taken. The host
    /// is reachable; the pair stays on the relay until a slot frees.
    #[error("host has no free direct session slot (429 {DIRECT_CAPACITY_CODE}); staying on relay")]
    Capacity,
}

/// Applies the one skip rule ([`symmetric_nat_skip`]) before any offer or punch: only a pair
/// whose BOTH classes are endpoint-dependent is skipped. A host that does not publish its class
/// reads as [`NatClass::Unknown`] and is always attempted.
pub fn check_nat_pair(own: NatClass, host: NatClass) -> Result<(), DirectConnectError> {
    if symmetric_nat_skip(own, host) {
        Err(DirectConnectError::SymmetricNat)
    } else {
        Ok(())
    }
}

/// Whether outbound UDP reached any STUN server during [`diagnose_nat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UdpOut {
    Ok,
    Blocked,
}

/// What `ferryx-cli direct nat` prints: the mapped address each default STUN server saw for
/// one socket (in [`DEFAULT_STUN_SERVERS`] order, `null` for no answer) and its class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NatDiagnosis {
    pub servers: Vec<String>,
    pub mapped_v4: Vec<Option<String>>,
    pub mapping: NatClass,
    pub udp_out: UdpOut,
}

impl NatDiagnosis {
    pub fn from_mapped(mapped: &[Option<SocketAddrV4>]) -> Self {
        Self {
            servers: DEFAULT_STUN_SERVERS
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            mapped_v4: mapped
                .iter()
                .map(|addr| addr.map(|addr| addr.to_string()))
                .collect(),
            mapping: NatClass::from_mapped(mapped),
            udp_out: if mapped.iter().any(Option::is_some) {
                UdpOut::Ok
            } else {
                UdpOut::Blocked
            },
        }
    }
}

/// Classifies this machine's NAT (D1.14): one fresh UDP socket asks both default STUN servers
/// for its mapped address and compares the full `ip:port`. Ends within the DNS budget plus
/// [`NAT_PROBE_TIMEOUT`]; `Err` only when no server name resolves to IPv4.
pub async fn diagnose_nat() -> Result<NatDiagnosis, String> {
    let deadline = tokio::time::Instant::now() + STUN_DNS_TIMEOUT;
    let resolved: Vec<Option<SocketAddr>> = resolve_stun_names(&DEFAULT_STUN_SERVERS, deadline)
        .await
        .into_iter()
        .map(|addrs| addrs.into_iter().find(SocketAddr::is_ipv4))
        .collect();
    let servers: Vec<SocketAddr> = resolved.iter().flatten().copied().collect();
    if servers.is_empty() {
        return Err("no STUN server name resolved to an IPv4 address".to_owned());
    }
    let socket = crate::paired_host::direct::bind_direct_socket(None)
        .await
        .map_err(|error| error.to_string())?;
    let mut answers = probe_nat_mapping(&socket, &servers, NAT_PROBE_TIMEOUT)
        .await
        .into_iter();
    let mapped: Vec<Option<SocketAddrV4>> = resolved
        .iter()
        .map(|server| server.and_then(|_| answers.next().flatten()))
        .collect();
    Ok(NatDiagnosis::from_mapped(&mapped))
}

fn transport(err: impl std::fmt::Display) -> DirectConnectError {
    DirectConnectError::Transport(err.to_string())
}

/// Everything one attempt needs; the caller resolves trust. A caller without a
/// provisioned host key must not start a worker (stay on relay).
#[derive(Clone)]
pub struct DirectAttempt {
    pub host_id: String,
    /// Relay (or host) base URL; without a tunnel the offer goes to
    /// `<base>/api/v1/direct/offer`.
    pub base_url: String,
    pub bearer: String,
    pub own_machine_id: String,
    pub host_machine_id: String,
    pub signing_key: SigningKey,
    pub host_key: VerifyingKey,
    /// The host's encrypted tunnel, which carries the offer when present.
    pub tunnel: Option<OfferTunnel>,
}

/// What opening the paired host's encrypted tunnel takes.
#[derive(Clone)]
pub struct OfferTunnel {
    pub host: HostView,
    pub attach: HostAttach,
    pub generation: u64,
}

impl OfferTunnel {
    /// `None` for a pairing without the machine's attach key.
    pub(crate) fn of(host: &HostView, lease: &CredentialLease) -> Option<Self> {
        Some(Self {
            host: host.clone(),
            attach: lease.attach()?.clone(),
            generation: lease.generation().0,
        })
    }
}

struct Worker {
    token: u64,
    generation: u64,
    handle: tokio::task::AbortHandle,
}

static WORKERS: LazyLock<Mutex<HashMap<String, Worker>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_WORKER_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Lock order is always WORKERS -> routes, and route teardown happens under the
/// WORKERS lock, so a retiring worker can never reset a successor's route.
fn retire_if_owner(routes: &DirectRoutes, host_id: &str, token: u64) {
    let mut workers = WORKERS.lock();
    if workers.get(host_id).is_some_and(|w| w.token == token) {
        workers.remove(host_id);
        routes.reset(host_id);
    }
}

/// Starts the per-host background worker if none is running. It keeps retrying
/// with backoff, publishes verified routes, re-punches after loss, and exits
/// (resetting the route) when `cancelled` resolves, e.g. credential revocation.
pub fn ensure_direct<C>(
    routes: &'static DirectRoutes,
    http: reqwest::Client,
    attempt: DirectAttempt,
    generation: u64,
    cancelled: C,
) where
    C: Future<Output = ()> + Send + 'static,
{
    let mut workers = WORKERS.lock();
    match workers.get(&attempt.host_id) {
        Some(w) if w.generation >= generation && !w.handle.is_finished() => return,
        Some(_) => {
            // A newer credential generation supersedes the old worker and route.
            if let Some(old) = workers.remove(&attempt.host_id) {
                old.handle.abort();
            }
            routes.reset(&attempt.host_id);
        }
        None => {}
    }
    let token = NEXT_WORKER_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let host_id = attempt.host_id.clone();
    // The task cannot observe WORKERS before this insert: it needs the lock we hold.
    let task = tokio::spawn(async move {
        // A paired host with a worker is reason to watch for network changes, which wake it.
        let _local_route = super::local_route::subscribe();
        tokio::select! {
            biased;
            _ = cancelled => {}
            _ = run_worker(routes, &http, &attempt) => {}
        }
        retire_if_owner(routes, &attempt.host_id, token);
    });
    workers.insert(
        host_id,
        Worker {
            token,
            generation,
            handle: task.abort_handle(),
        },
    );
}

pub fn is_running(host_id: &str, generation: u64) -> bool {
    WORKERS
        .lock()
        .get(host_id)
        .is_some_and(|w| w.generation >= generation && !w.handle.is_finished())
}

/// Stops the worker for `generation` (or older) and drops its direct route.
/// A worker for a newer generation is left untouched.
pub fn stop_direct(routes: &DirectRoutes, host_id: &str, generation: u64) {
    let mut workers = WORKERS.lock();
    if workers
        .get(host_id)
        .is_some_and(|w| w.generation > generation)
    {
        return;
    }
    if let Some(worker) = workers.remove(host_id) {
        worker.handle.abort();
    }
    // Under the lock: an aborted worker's late cleanup sees a different (or no)
    // owner token and leaves any successor untouched.
    routes.reset(host_id);
}

async fn run_worker(routes: &DirectRoutes, http: &reqwest::Client, attempt: &DirectAttempt) {
    let host_id = attempt.host_id.as_str();
    let metrics = routes.metrics();
    let mut failures: u32 = 0;
    let mut network_seen = network_epoch();
    loop {
        let Some(epoch) = routes.begin_attempt(host_id, Instant::now()) else {
            if sleep_unless_network_changed(RETRY_BASE, &mut network_seen).await {
                failures = 0;
            }
            continue;
        };
        let phase = Phase::default();
        let outcome =
            tokio::time::timeout(DIRECT_ATTEMPT_BUDGET, negotiate(http, attempt, &phase)).await;
        // A symmetric-NAT skip is a predicted relay outcome (D1.14), not an attempt: M5 counts
        // it apart from real failures.
        if !matches!(outcome, Ok(Err(DirectConnectError::SymmetricNat))) {
            metrics.record_attempt(DirectSide::Client, host_id);
        }
        match outcome {
            Ok(Ok((origin, conn, guard))) => {
                let relay = live_relay_client(host_id);
                let rtt = conn.rtt();
                match publish_unless_slower(routes, host_id, epoch, origin, guard, rtt, relay).await
                {
                    Publication::Superseded => continue,
                    // Falls through to the backoff of any failed attempt.
                    Publication::Refused => {}
                    Publication::Published => {
                        metrics.record_success(DirectSide::Client, host_id);
                        metrics.record_rtt(DirectSide::Client, host_id, conn.rtt());
                        hold_direct_route(routes, host_id, epoch, &conn).await;
                        // The route worked, so the next failure is the first of a new run and is
                        // reported at info. When to re-punch is the route cache's call: a route
                        // that died before `DIRECT_STABLE_HOLD` keeps its streak there and backs
                        // off further.
                        failures = 0;
                        if sleep_unless_network_changed(RETRY_BASE, &mut network_seen).await {
                            routes.clear_backoff(host_id);
                        }
                        continue;
                    }
                }
            }
            Ok(Err(err @ (DirectConnectError::Unsupported | DirectConnectError::SymmetricNat))) => {
                let reason = DirectFailureReason::from_connect_error(&err);
                if err == DirectConnectError::SymmetricNat {
                    metrics.record_skip(DirectSide::Client, host_id, reason);
                } else {
                    metrics.record_failure(DirectSide::Client, host_id, reason);
                }
                log_attempt_failure(host_id, &err, failures.saturating_add(1));
                routes.fail(host_id, epoch, Instant::now());
                failures = failures.max(6);
            }
            Ok(Err(err)) => {
                metrics.record_failure(
                    DirectSide::Client,
                    host_id,
                    DirectFailureReason::from_connect_error(&err),
                );
                log_attempt_failure(host_id, &err, failures.saturating_add(1));
                routes.fail(host_id, epoch, Instant::now());
            }
            Err(_) => {
                let step = phase.current();
                metrics.record_failure(DirectSide::Client, host_id, DirectFailureReason::Timeout);
                log_attempt_failure(
                    host_id,
                    &transport(format!("whole negotiation timed out during {step}")),
                    failures.saturating_add(1),
                );
                routes.fail(host_id, epoch, Instant::now());
            }
        }
        failures = failures.saturating_add(1);
        // A network change (the relay link came back after a drop) ends the wait early, and so
        // does one that came while this attempt was negotiating: the failures above may have
        // been caused by the old network, not by this host.
        if sleep_unless_network_changed(worker_backoff(failures), &mut network_seen).await {
            failures = 0;
            routes.clear_backoff(host_id);
        }
    }
}

/// What became of a verified QUIC route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Publication {
    Published,
    /// A newer attempt or a reset owns the host now.
    Superseded,
    /// The live relay mux is faster.
    Refused,
}

/// Publishes a verified route unless it is slower than the live relay mux (D20). A refused route
/// is dropped, counted as a failed attempt and backed off like one.
async fn publish_unless_slower(
    routes: &DirectRoutes,
    host_id: &str,
    epoch: u64,
    origin: String,
    guard: DirectGuard,
    rtt: Duration,
    relay: Option<Arc<RelayMuxClient>>,
) -> Publication {
    if let Some(relay) = relay {
        if let Some(refusal) = slower_than_relay(&relay, std::future::ready(Some(rtt))).await {
            routes.metrics().record_failure(
                DirectSide::Client,
                host_id,
                DirectFailureReason::SlowerThanRelay,
            );
            tracing::info!(
                host_id,
                direct_rtt = ?rtt,
                relay_rtt = ?refusal.relay,
                "direct route is slower than the relay; staying on relay"
            );
            routes.fail(host_id, epoch, Instant::now());
            return Publication::Refused;
        }
    }
    if routes.publish(host_id, epoch, origin, guard) {
        Publication::Published
    } else {
        Publication::Superseded
    }
}

/// Keeps a published route until its connection ends, then falls back to the relay. The liveness
/// watch [`expose_on_loopback`] starts closes a connection whose peer went silent, so a blackholed
/// path ends here within `LIVENESS_DEADLINE` instead of the QUIC idle timeout.
async fn hold_direct_route(
    routes: &DirectRoutes,
    host_id: &str,
    epoch: u64,
    conn: &quinn::Connection,
) {
    let reason = conn.closed().await;
    tracing::info!(host_id, %reason, "direct path lost; falling back to relay");
    routes.mark_disconnected(host_id, epoch, Instant::now());
}

fn log_attempt_failure(host_id: &str, error: &DirectConnectError, consecutive_failures: u32) {
    if consecutive_failures == 1 {
        tracing::info!(host_id, %error, consecutive_failures, "direct attempt failed; staying on relay");
    } else {
        tracing::debug!(host_id, %error, consecutive_failures, "direct attempt failed; staying on relay");
    }
}

pub(crate) fn worker_backoff(failures: u32) -> Duration {
    super::direct_route::backoff(failures)
}

/// One negotiation within [`DIRECT_ATTEMPT_BUDGET`], outside the route cache and without retry.
/// `ferryx-cli direct probe --route direct` measures over it, so a failed attempt surfaces as its
/// reason instead of falling back to the relay. Returns the loopback origin and the guard that
/// keeps the QUIC bridge alive.
pub(crate) async fn connect_once(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
) -> Result<(String, DirectGuard), (DirectFailureReason, String)> {
    let phase = Phase::default();
    match tokio::time::timeout(DIRECT_ATTEMPT_BUDGET, negotiate(http, attempt, &phase)).await {
        Ok(Ok((origin, _conn, guard))) => Ok((origin, guard)),
        Ok(Err(error)) => Err((
            DirectFailureReason::from_connect_error(&error),
            error.to_string(),
        )),
        Err(_) => Err((
            DirectFailureReason::Timeout,
            format!("whole negotiation timed out during {}", phase.current()),
        )),
    }
}

/// The step a negotiation is in, so an attempt that runs out of [`DIRECT_ATTEMPT_BUDGET`] names
/// the step that was still running instead of a bare timeout.
#[derive(Default)]
struct Phase(Mutex<&'static str>);

impl Phase {
    fn enter(&self, step: &'static str) {
        *self.0.lock() = step;
    }

    fn current(&self) -> &'static str {
        *self.0.lock()
    }
}

#[cfg(test)]
pub(crate) fn offer_url(base_url: &str) -> Result<Url, DirectConnectError> {
    api_url(base_url, &DIRECT_OFFER_PATH)
}

fn api_url(base_url: &str, route: &[&str]) -> Result<Url, DirectConnectError> {
    let mut url = Url::parse(base_url).map_err(transport)?;
    url.path_segments_mut()
        .map_err(|_| transport("base url cannot be a base"))?
        .pop_if_empty()
        .extend(["api", "v1"])
        .extend(route);
    Ok(url)
}

/// What the host's `/api/v1/capabilities` says about direct offers. Every field defaults, so an
/// old host (no field, or no readable document) gets v1 and reads as NAT class unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostDirectCapabilities {
    #[serde(default)]
    pub direct_offer_v2: bool,
    #[serde(default)]
    pub direct_nat_class: NatClass,
}

/// The offer this client sends: v2 only to a host that advertised it, and only while
/// `FERRYX_DIRECT_OFFER_V2` is not `0` here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfferVersion {
    V1,
    V2 { host_nat_class: NatClass },
}

pub(crate) async fn select_offer_version(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    v2_enabled: bool,
) -> OfferVersion {
    if !v2_enabled {
        return OfferVersion::V1;
    }
    let capabilities =
        tokio::time::timeout(CAPABILITIES_BUDGET, host_direct_capabilities(http, attempt))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
    if capabilities.direct_offer_v2 {
        OfferVersion::V2 {
            host_nat_class: capabilities.direct_nat_class,
        }
    } else {
        OfferVersion::V1
    }
}

async fn host_direct_capabilities(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
) -> Option<HostDirectCapabilities> {
    let response = exchange(
        http,
        attempt,
        "GET",
        &["capabilities"],
        None,
        MAX_CAPABILITIES_BYTES,
    )
    .await
    .ok()?;
    if response.status != 200 {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

/// One request to the host's gateway. A host paired with an attach key is asked through its
/// encrypted tunnel, because the relay refuses plaintext requests; the base URL alone serves a
/// host without one. A plain body longer than `limit` comes back empty.
async fn exchange(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    method: &'static str,
    route: &[&str],
    body: Option<Vec<u8>>,
    limit: usize,
) -> Result<HttpResponse, DirectConnectError> {
    if let Some(tunnel) = &attempt.tunnel {
        let mut headers = vec![
            ("Authorization", format!("Bearer {}", attempt.bearer)),
            ("Accept", "application/json".to_owned()),
            ("X-Ferryx-Client-Build", CLIENT_BUILD.to_owned()),
        ];
        if body.is_some() {
            headers.push(("Content-Type", "application/json".to_owned()));
        }
        let host = &tunnel.host;
        let relay_origin = crate::remote::relay_client::live_relay_url(&host.relay_origin);
        let target = SecureTarget {
            http,
            host_id: &host.host_id,
            generation: tunnel.generation,
            relay_origin: &relay_origin,
            machine_id: &host.machine_id,
            display_label: &host.display_label,
            ssh_host_id: host.ssh_host_id.as_deref(),
            attach: &tunnel.attach,
            bearer: &attempt.bearer,
            published_origins: &host.published_origins,
            session_kind: SessionKind::Http,
        };
        let path = format!("/api/v1/{}", route.join("/"));
        return shared_request(
            &target,
            method,
            &path,
            &headers,
            body.as_deref(),
            limit,
            method == "GET",
        )
        .await
        .map_err(|error| transport(error.code));
    }
    let url = api_url(&attempt.base_url, route)?;
    let mut request = match body {
        Some(body) => http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body),
        None => http.get(url),
    };
    request = request.bearer_auth(&attempt.bearer);
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status().as_u16();
    let body = read_capped(&mut response, limit).await.map_err(transport)?;
    Ok(HttpResponse {
        status,
        headers: Vec::new(),
        body: body.unwrap_or_default(),
    })
}

/// Reads a response body of at most `limit` bytes; `Ok(None)` when it is longer. A relay or
/// host answer is untrusted, so no body is read past its bound.
async fn read_capped(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

async fn stun_servers() -> Vec<SocketAddr> {
    #[cfg(test)]
    if let Ok(servers) = TEST_STUN_SERVERS.try_with(Clone::clone) {
        return servers;
    }
    resolve_stun_names(
        &DEFAULT_STUN_SERVERS,
        tokio::time::Instant::now() + STUN_DNS_TIMEOUT,
    )
    .await
    .into_iter()
    .flatten()
    .filter(SocketAddr::is_ipv4)
    .collect()
}

async fn negotiate(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    phase: &Phase,
) -> Result<(String, quinn::Connection, DirectGuard), DirectConnectError> {
    phase.enter("capabilities");
    match select_offer_version(http, attempt, offer_v2_enabled()).await {
        OfferVersion::V1 => negotiate_v1(http, attempt, phase).await,
        OfferVersion::V2 { host_nat_class } => {
            negotiate_v2(http, attempt, host_nat_class, phase).await
        }
    }
}

async fn negotiate_v1(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    phase: &Phase,
) -> Result<(String, quinn::Connection, DirectGuard), DirectConnectError> {
    phase.enter("bind");
    let socket = crate::paired_host::direct::bind_direct_socket(
        crate::paired_host::direct::preferred_local_port(),
    )
    .await
    .map_err(transport)?;
    phase.enter("stun");
    let public_endpoint = discover_public_endpoint(&socket, &stun_servers().await)
        .await
        .map_err(transport)?;
    let cert = generate_ephemeral_cert().map_err(transport)?;
    let punch_nonce: [u8; 32] = rand::random();
    let envelope = DirectOfferEnvelope {
        version: 1,
        source_machine_id: attempt.own_machine_id.clone(),
        target_machine_id: attempt.host_machine_id.clone(),
        offer: DirectConnectionOffer::new(
            offer_session_id(&attempt.own_machine_id, &attempt.host_machine_id),
            public_endpoint,
            cert.cert_der.clone(),
            punch_nonce,
            DirectRole::Initiator,
            &attempt.signing_key,
        ),
    };

    phase.enter("offer");
    let answer: DirectAnswerEnvelope = post_offer(http, attempt, &envelope).await?;
    check_answer(&envelope.offer, &answer, &attempt.host_key)
        .map_err(|_| DirectConnectError::Untrusted)?;
    let peer: SocketAddrV4 = answer.answer.public_endpoint;
    phase.enter("punch");
    execute_nonce_punch(
        &socket,
        peer,
        punch_nonce,
        answer.answer.punch_nonce,
        PUNCH_BUDGET,
    )
    .await
    .map_err(transport)?;

    phase.enter("quic");
    let endpoint = create_quic_endpoint(
        socket.into_std().map_err(transport)?,
        &cert,
        &answer.answer.cert_der,
        false,
    )
    .map_err(transport)?;
    let conn = endpoint
        .connect(SocketAddr::V4(peer), QUIC_SERVER_NAME)
        .map_err(transport)?
        .await
        .map_err(transport)?;
    phase.enter("loopback");
    expose_on_loopback(conn, endpoint).await
}

/// D1.2: publish every candidate (LAN, server-reflexive, IPv6) with this side's NAT class,
/// skip a pair whose both ends are endpoint-dependent before any offer, and race the punch and
/// pinned QUIC handshake over every candidate pair.
async fn negotiate_v2(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    host_nat_class: NatClass,
    phase: &Phase,
) -> Result<(String, quinn::Connection, DirectGuard), DirectConnectError> {
    phase.enter("bind");
    let socket = crate::paired_host::direct::bind_direct_socket(
        crate::paired_host::direct::preferred_local_port(),
    )
    .await
    .map_err(transport)?;
    let socket_v6 = bind_v6_socket().await;
    let stun: Vec<String> = DEFAULT_STUN_SERVERS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    phase.enter("gather");
    let gathered =
        gather_candidates(&socket, socket_v6.as_ref(), &stun, CANDIDATE_GATHER_BUDGET).await;
    check_nat_pair(gathered.nat_class, host_nat_class)?;
    if gathered.candidates.is_empty() {
        return Err(transport("no direct candidate address"));
    }
    let cert = generate_ephemeral_cert().map_err(transport)?;
    let punch_nonce: [u8; 32] = rand::random();
    let envelope = DirectOfferEnvelopeV2 {
        version: 2,
        source_machine_id: attempt.own_machine_id.clone(),
        target_machine_id: attempt.host_machine_id.clone(),
        offer: DirectOfferV2::new_at(
            offer_session_id(&attempt.own_machine_id, &attempt.host_machine_id),
            gathered.candidates,
            cert.cert_der.clone(),
            punch_nonce,
            unix_now_ms(),
            gathered.nat_class,
            &attempt.signing_key,
        ),
    };

    phase.enter("offer");
    let answer: DirectAnswerEnvelopeV2 = post_offer(http, attempt, &envelope).await?;
    check_answer_v2(&envelope.offer, &answer, &attempt.host_key)
        .map_err(|_| DirectConnectError::Untrusted)?;
    phase.enter("punch");
    let sockets: Vec<tokio::net::UdpSocket> = std::iter::once(socket).chain(socket_v6).collect();
    let (conn, endpoint) = punch_and_handshake(
        sockets,
        &answer.answer.candidates,
        HandshakePlan {
            cert: &cert,
            peer_cert_der: &answer.answer.cert_der,
            local_nonce: punch_nonce,
            peer_nonce: answer.answer.punch_nonce,
            punch_budget: PUNCH_BUDGET,
            side: HandshakeSide::Client(QUIC_SERVER_NAME),
        },
    )
    .await
    .map_err(transport)?;
    phase.enter("loopback");
    expose_on_loopback(conn, endpoint).await
}

/// Serves the verified QUIC connection on a loopback-only listener and returns its origin.
async fn expose_on_loopback(
    conn: quinn::Connection,
    endpoint: quinn::Endpoint,
) -> Result<(String, quinn::Connection, DirectGuard), DirectConnectError> {
    // Loopback only: the adapter must never be reachable from the network.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(transport)?;
    let origin = format!("http://{}", listener.local_addr().map_err(transport)?);
    let bridge = bridge_tcp_listener_to_quic(listener, conn.clone());
    let mux = DatagramMux::new();
    let reader = spawn_datagram_reader(conn.clone(), Arc::clone(&mux));
    let liveness = spawn_liveness_watch(conn.clone());
    let mut guard = DirectGuard::new(conn.clone(), endpoint).with_datagram_mux(mux);
    guard.track(bridge.abort_handle());
    guard.track(reader.abort_handle());
    guard.track(liveness.abort_handle());
    Ok((origin, conn, guard))
}

pub(crate) async fn post_offer<Offer, Answer>(
    http: &reqwest::Client,
    attempt: &DirectAttempt,
    envelope: &Offer,
) -> Result<Answer, DirectConnectError>
where
    Offer: Serialize,
    Answer: serde::de::DeserializeOwned,
{
    let body = serde_json::to_vec(envelope).map_err(transport)?;
    let response = exchange(
        http,
        attempt,
        "POST",
        &DIRECT_OFFER_PATH,
        Some(body),
        MAX_DIRECT_BODY_BYTES,
    )
    .await?;
    let status = reqwest::StatusCode::from_u16(response.status).map_err(transport)?;
    // Older hosts/relays reject the unknown route: treat as "no direct", not an error.
    if matches!(status.as_u16(), 403..=405) {
        return Err(DirectConnectError::Unsupported);
    }
    // 402 is the relay refusing this account's direct offer (no paid plan / suspended), not a
    // transient break: the host is reachable and the relay is answering. Reporting it as a
    // transport failure made every retry look like a network fault and logged a bare
    // "402 Payment Required" with no hint that the relay had answered. Unsupported is the same
    // class as 403..=405 — the host offers no usable direct route — and the worker's backoff
    // already treats it as a long-lived condition instead of a flapping one.
    if status == 402 {
        // The relay names the reason in the body (REMOTE_SUSPENDED vs PLAN_LIMIT_REACHED) along
        // with the plan and grace deadline. Dropping it left the operator with a bare status code
        // and no way to tell a suspended account from an exhausted plan.
        tracing::warn!(
            %status,
            detail = %String::from_utf8_lossy(&response.body).chars().take(512).collect::<String>(),
            "relay refused the direct offer; staying on relay"
        );
        return Err(DirectConnectError::Unsupported);
    }
    if status == 409 {
        // A v2 host refuses an offer whose both ends are endpoint-dependent NAT (D1.14).
        let code = error_code(&response.body);
        if code.as_deref() == Some(DIRECT_SYMMETRIC_NAT_CODE) {
            return Err(DirectConnectError::SymmetricNat);
        }
        return Err(transport(format!("offer rejected: {status}")));
    }
    if status == 429 {
        // The host's session pool is full. Any other 429 (the relay's admission answers
        // `RATE_LIMITED`) stays a transport failure, named by its code.
        let code = error_code(&response.body);
        if code.as_deref() == Some(DIRECT_CAPACITY_CODE) {
            return Err(DirectConnectError::Capacity);
        }
        return Err(transport(format!(
            "offer rejected: {status} {}",
            code.unwrap_or_default()
        )));
    }
    if !status.is_success() {
        return Err(transport(format!("offer rejected: {status}")));
    }
    serde_json::from_slice(&response.body).map_err(|_| DirectConnectError::Untrusted)
}

/// The machine error code (`error.code`) of a refusal body, if it has one.
fn error_code(body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    value["error"]["code"].as_str().map(str::to_owned)
}

#[cfg(test)]
tokio::task_local! {
    /// STUN servers a test negotiation uses instead of the public ones, scoped to one task.
    pub(crate) static TEST_STUN_SERVERS: Vec<SocketAddr>;
}

#[cfg(test)]
#[path = "direct_liveness_tests.rs"]
mod liveness_tests;
#[cfg(test)]
#[path = "direct_connect_tests.rs"]
mod tests;
