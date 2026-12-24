//! Direct-path telemetry: per-peer attempts, successes, typed failure reasons, the current
//! route and recent RTT samples. One process-wide registry ([`GLOBAL_DIRECT_METRICS`]) is fed
//! by the client-side negotiator (`direct_connect`), the route cache (`direct_route`) and the
//! host-side offer handler (`remote::direct_api`); the daemon answers
//! `DaemonRequest::DirectPathStatus` from it and `ferryx-cli direct status` prints it.
//!
//! Only peer machine ids are kept, never an address: a candidate list lives in the negotiator
//! for one attempt and is not copied here.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::direct_connect::DirectConnectError;
use super::direct_route::RouteState;
use super::route_view::HostRouteState;

/// RTT samples kept per peer.
pub const RTT_SAMPLE_CAPACITY: usize = 256;
/// Peers kept at once; the least recently touched one is evicted beyond this.
pub const MAX_TRACKED_PEERS: usize = 256;

/// Why one direct attempt ended without a direct path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DirectFailureReason {
    /// The host (or relay) offers no direct path: old host, 403..=405, or 402 on the client.
    Unsupported,
    /// The answer failed verification, or no host key is pinned.
    Untrusted,
    /// STUN, punch, QUIC or HTTP transport failed.
    Transport,
    /// The whole negotiation ran past its budget.
    Timeout,
    /// Host side: the account's host lease is missing (402 `REMOTE_SUSPENDED`).
    Suspended,
    /// Host side: every negotiation slot is taken (429). Client side: the host answered 429
    /// `CAPACITY_EXCEEDED`.
    Capacity,
    /// Host side: the offer was refused for any other reason (auth, malformed, expired).
    Refused,
    /// Both ends are endpoint-dependent (symmetric) NAT, so the punch was skipped (D1.14). A
    /// predicted relay outcome, not a failed attempt: M5 does not count it as a failure.
    SymmetricNat,
    /// Client side: the route works but answers slower than the live relay, so it is not used.
    SlowerThanRelay,
}

impl DirectFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Untrusted => "untrusted",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::Suspended => "suspended",
            Self::Capacity => "capacity",
            Self::Refused => "refused",
            Self::SymmetricNat => "symmetric_nat",
            Self::SlowerThanRelay => "slowerThanRelay",
        }
    }

    /// Client-side classification of one failed negotiation.
    pub fn from_connect_error(error: &DirectConnectError) -> Self {
        match error {
            DirectConnectError::Unsupported => Self::Unsupported,
            DirectConnectError::Untrusted => Self::Untrusted,
            DirectConnectError::Transport(_) => Self::Transport,
            DirectConnectError::SymmetricNat => Self::SymmetricNat,
            DirectConnectError::Capacity => Self::Capacity,
        }
    }

    /// Host-side classification of a refused offer by the status it was answered with.
    pub fn from_offer_status(status: u16) -> Self {
        match status {
            402 => Self::Suspended,
            403 => Self::Untrusted,
            404 => Self::Unsupported,
            409 => Self::SymmetricNat,
            429 => Self::Capacity,
            500..=599 => Self::Transport,
            _ => Self::Refused,
        }
    }
}

/// Which end of the direct negotiation this process was for the peer.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum DirectSide {
    /// This process dialled the peer (desktop client / daemon acting as a paired-host client).
    #[default]
    Client,
    /// This process answered the peer's offer (the host's gateway).
    Host,
}

/// One peer's counters as they travel to the CLI and the GUI. Every field defaults, so a reader
/// built before a field existed still decodes a newer daemon's answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DirectPeerStatus {
    /// Client side: the paired host id; host side: the offering machine id.
    pub peer_id: String,
    pub side: DirectSide,
    pub attempts: u64,
    pub successes: u64,
    /// Failure count keyed by [`DirectFailureReason::as_str`]. A string key keeps reasons added
    /// later (for example by NAT diagnosis) readable by an older CLI.
    pub failures: BTreeMap<String, u64>,
    /// Attempts not made because their outcome was already known (a `symmetric_nat` pair,
    /// D1.14), keyed like `failures`. Counted neither as attempts nor as failures (M5).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub skips: BTreeMap<String, u64>,
    /// Client side only: the route requests to this host take now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<HostRouteState>,
    /// Unix milliseconds of the last route change (client) or offer outcome (host).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_change_unix_ms: Option<u64>,
    pub rtt_samples: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_p50_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_p95_ms: Option<f64>,
}

/// Answer of `DaemonRequest::DirectPathStatus`, and the GUI's `directPath` status object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DirectPathStatusResponse {
    pub peers: Vec<DirectPeerStatus>,
}

#[derive(Default)]
struct PeerEntry {
    attempts: u64,
    successes: u64,
    failures: BTreeMap<DirectFailureReason, u64>,
    skips: BTreeMap<DirectFailureReason, u64>,
    route: Option<HostRouteState>,
    last_change_unix_ms: Option<u64>,
    rtt_ms: VecDeque<f64>,
    touched: u64,
}

#[derive(Default)]
struct Registry {
    peers: HashMap<(DirectSide, String), PeerEntry>,
    clock: u64,
}

impl Registry {
    fn entry(&mut self, side: DirectSide, peer: &str) -> &mut PeerEntry {
        self.clock += 1;
        let key = (side, peer.to_owned());
        if !self.peers.contains_key(&key) && self.peers.len() >= MAX_TRACKED_PEERS {
            if let Some(oldest) = self
                .peers
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
            {
                self.peers.remove(&oldest);
            }
        }
        let clock = self.clock;
        let entry = self.peers.entry(key).or_default();
        entry.touched = clock;
        entry
    }
}

#[derive(Default)]
pub struct DirectPathMetrics {
    inner: Mutex<Registry>,
}

pub static GLOBAL_DIRECT_METRICS: LazyLock<Arc<DirectPathMetrics>> =
    LazyLock::new(|| Arc::new(DirectPathMetrics::default()));

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Nearest-rank p50 and p95 of `samples`; `None` for an empty set.
pub fn percentiles(samples: &[f64]) -> Option<(f64, f64)> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = |p: f64| {
        let index = (p * sorted.len() as f64).ceil() as usize;
        sorted[index.clamp(1, sorted.len()) - 1]
    };
    Some((rank(0.50), rank(0.95)))
}

impl DirectPathMetrics {
    pub fn record_attempt(&self, side: DirectSide, peer: &str) {
        self.inner.lock().entry(side, peer).attempts += 1;
    }

    pub fn record_success(&self, side: DirectSide, peer: &str) {
        let mut registry = self.inner.lock();
        let entry = registry.entry(side, peer);
        entry.successes += 1;
        if side == DirectSide::Host {
            entry.last_change_unix_ms = Some(unix_now_ms());
        }
    }

    pub fn record_failure(&self, side: DirectSide, peer: &str, reason: DirectFailureReason) {
        let mut registry = self.inner.lock();
        let entry = registry.entry(side, peer);
        *entry.failures.entry(reason).or_default() += 1;
        if side == DirectSide::Host {
            entry.last_change_unix_ms = Some(unix_now_ms());
        }
    }

    /// An attempt skipped before any offer or punch (D1.14): not an attempt and not a failure.
    pub fn record_skip(&self, side: DirectSide, peer: &str, reason: DirectFailureReason) {
        let mut registry = self.inner.lock();
        let entry = registry.entry(side, peer);
        *entry.skips.entry(reason).or_default() += 1;
        if side == DirectSide::Host {
            entry.last_change_unix_ms = Some(unix_now_ms());
        }
    }

    /// Client side: the route cache moved `host_id` to `state`.
    pub fn record_route(&self, host_id: &str, state: &RouteState) {
        let route = HostRouteState::from(state);
        let mut registry = self.inner.lock();
        let entry = registry.entry(DirectSide::Client, host_id);
        if entry.route != Some(route) {
            entry.route = Some(route);
            entry.last_change_unix_ms = Some(unix_now_ms());
        }
    }

    pub fn record_rtt(&self, side: DirectSide, peer: &str, rtt: Duration) {
        let mut registry = self.inner.lock();
        let samples = &mut registry.entry(side, peer).rtt_ms;
        if samples.len() == RTT_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(rtt.as_secs_f64() * 1000.0);
    }

    /// Every tracked peer, ordered by side then peer id.
    pub fn snapshot(&self) -> DirectPathStatusResponse {
        let registry = self.inner.lock();
        let mut peers: Vec<DirectPeerStatus> = registry
            .peers
            .iter()
            .map(|((side, peer), entry)| {
                let samples: Vec<f64> = entry.rtt_ms.iter().copied().collect();
                let rtt = percentiles(&samples);
                DirectPeerStatus {
                    peer_id: peer.clone(),
                    side: *side,
                    attempts: entry.attempts,
                    successes: entry.successes,
                    failures: entry
                        .failures
                        .iter()
                        .map(|(reason, count)| (reason.as_str().to_owned(), *count))
                        .collect(),
                    skips: entry
                        .skips
                        .iter()
                        .map(|(reason, count)| (reason.as_str().to_owned(), *count))
                        .collect(),
                    route: entry.route,
                    last_change_unix_ms: entry.last_change_unix_ms,
                    rtt_samples: samples.len(),
                    rtt_p50_ms: rtt.map(|(p50, _)| p50),
                    rtt_p95_ms: rtt.map(|(_, p95)| p95),
                }
            })
            .collect();
        peers.sort_by(|a, b| (a.side, &a.peer_id).cmp(&(b.side, &b.peer_id)));
        DirectPathStatusResponse { peers }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired_host::direct_route::{DirectGuard, DirectRoutes};
    use std::time::Instant;

    fn peer<'a>(
        status: &'a DirectPathStatusResponse,
        side: DirectSide,
        id: &str,
    ) -> &'a DirectPeerStatus {
        status
            .peers
            .iter()
            .find(|peer| peer.side == side && peer.peer_id == id)
            .unwrap_or_else(|| panic!("no {side:?} peer {id} in {status:?}"))
    }

    #[test]
    fn metrics_count_failure_reasons_by_variant() {
        let metrics = DirectPathMetrics::default();
        let errors = [
            DirectConnectError::Unsupported,
            DirectConnectError::Untrusted,
            DirectConnectError::Transport("punch timed out".into()),
            DirectConnectError::Transport("quic handshake".into()),
        ];
        for error in &errors {
            metrics.record_attempt(DirectSide::Client, "host-a");
            metrics.record_failure(
                DirectSide::Client,
                "host-a",
                DirectFailureReason::from_connect_error(error),
            );
        }
        metrics.record_attempt(DirectSide::Client, "host-a");
        metrics.record_failure(DirectSide::Client, "host-a", DirectFailureReason::Timeout);
        metrics.record_attempt(DirectSide::Client, "host-a");
        metrics.record_success(DirectSide::Client, "host-a");
        // Host-side refusals are classified by the status the offer was answered with.
        metrics.record_attempt(DirectSide::Host, "client-b");
        metrics.record_failure(
            DirectSide::Host,
            "client-b",
            DirectFailureReason::from_offer_status(402),
        );
        metrics.record_attempt(DirectSide::Host, "client-b");
        metrics.record_failure(
            DirectSide::Host,
            "client-b",
            DirectFailureReason::from_offer_status(503),
        );

        let status = metrics.snapshot();
        let client = peer(&status, DirectSide::Client, "host-a");
        assert_eq!(client.attempts, 6);
        assert_eq!(client.successes, 1);
        let expected: BTreeMap<String, u64> = [
            ("unsupported", 1),
            ("untrusted", 1),
            ("transport", 2),
            ("timeout", 1),
        ]
        .into_iter()
        .map(|(reason, count)| (reason.to_owned(), count))
        .collect();
        assert_eq!(client.failures, expected);
        let host = peer(&status, DirectSide::Host, "client-b");
        assert_eq!(host.attempts, 2);
        assert_eq!(host.failures.get("suspended"), Some(&1));
        assert_eq!(host.failures.get("transport"), Some(&1));
        assert!(host.route.is_none(), "a host-side peer has no client route");
        assert!(host.last_change_unix_ms.is_some());

        // The wire form is camelCase with string reason keys and round-trips.
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["peers"][0]["peerId"], "host-a");
        assert_eq!(json["peers"][0]["side"], "client");
        assert_eq!(json["peers"][0]["failures"]["transport"], 2);
        let back: DirectPathStatusResponse = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);
        // An older reader's view: unknown reasons and fields are carried or ignored, not refused.
        let newer = serde_json::json!({
            "peers": [{ "peerId": "h", "failures": { "symmetric_nat": 3 }, "futureField": true }],
            "futureTop": 1
        });
        let decoded: DirectPathStatusResponse = serde_json::from_value(newer).unwrap();
        assert_eq!(decoded.peers[0].failures.get("symmetric_nat"), Some(&3));
    }

    #[test]
    fn route_transition_updates_current_route() {
        let routes = DirectRoutes::new();
        let metrics = Arc::clone(routes.metrics());
        let route_of = || peer(&metrics.snapshot(), DirectSide::Client, "host-r").route;

        let epoch = routes
            .begin_attempt("host-r", Instant::now())
            .expect("first attempt");
        assert_eq!(route_of(), Some(HostRouteState::Attempting));
        let first_change =
            peer(&metrics.snapshot(), DirectSide::Client, "host-r").last_change_unix_ms;
        assert!(first_change.is_some());

        assert!(routes.publish(
            "host-r",
            epoch,
            "http://127.0.0.1:1".into(),
            DirectGuard::default()
        ));
        assert_eq!(route_of(), Some(HostRouteState::Direct));

        routes.mark_disconnected("host-r", epoch, Instant::now());
        assert_eq!(route_of(), Some(HostRouteState::Disconnected));

        routes.reset("host-r");
        assert_eq!(route_of(), Some(HostRouteState::Relay));

        // A stale epoch changes nothing, so the metric does not move either.
        routes.mark_disconnected("host-r", epoch, Instant::now());
        assert_eq!(route_of(), Some(HostRouteState::Relay));
        // The address of a direct route never reaches the metrics.
        assert!(!serde_json::to_string(&metrics.snapshot())
            .unwrap()
            .contains("127.0.0.1"));
    }

    #[test]
    fn skips_are_neither_attempts_nor_failures() {
        let metrics = DirectPathMetrics::default();
        metrics.record_skip(DirectSide::Client, "h", DirectFailureReason::SymmetricNat);
        metrics.record_skip(DirectSide::Client, "h", DirectFailureReason::SymmetricNat);
        metrics.record_attempt(DirectSide::Client, "h");
        metrics.record_failure(DirectSide::Client, "h", DirectFailureReason::Transport);
        let status = metrics.snapshot();
        let entry = peer(&status, DirectSide::Client, "h");
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.failures.get("symmetric_nat"), None);
        assert_eq!(entry.skips.get("symmetric_nat"), Some(&2));
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["peers"][0]["skips"]["symmetric_nat"], 2);
        // A peer that never skipped carries no `skips` key, so older readers see today's shape.
        let quiet = DirectPathMetrics::default();
        quiet.record_attempt(DirectSide::Host, "q");
        assert!(serde_json::to_value(quiet.snapshot()).unwrap()["peers"][0]
            .get("skips")
            .is_none());
    }

    #[test]
    fn rtt_ring_keeps_the_newest_samples_and_peers_are_bounded() {
        let metrics = DirectPathMetrics::default();
        for ms in 0..(RTT_SAMPLE_CAPACITY as u64 + 10) {
            metrics.record_rtt(DirectSide::Client, "h", Duration::from_millis(ms));
        }
        let status = metrics.snapshot();
        let entry = peer(&status, DirectSide::Client, "h");
        assert_eq!(entry.rtt_samples, RTT_SAMPLE_CAPACITY);
        // Samples 10..=265 remain: p50 is rank 128 -> 137 ms.
        assert_eq!(entry.rtt_p50_ms, Some(137.0));

        for index in 0..(MAX_TRACKED_PEERS + 5) {
            metrics.record_attempt(DirectSide::Host, &format!("peer-{index}"));
        }
        assert_eq!(metrics.snapshot().peers.len(), MAX_TRACKED_PEERS);
    }
}
