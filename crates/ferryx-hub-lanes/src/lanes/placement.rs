//! Where a queued lane runs when this machine refuses it: the paired host with the best
//! resource score, from a fresh resource sample of each host. A host that cannot be listed or
//! sampled, or whose sample is stale, is skipped with a structured reason. One seat on the
//! winner is reserved in the same critical section that picks it, so two placements racing for
//! the last open seat on a host never both land there.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::signals::{parse_signals, DoneSignal};
use crate::agent_control::{AgentControl, AgentOp};

/// Bound on one host's answers (its list and its resource sample, read together).
const HOST_TIMEOUT: Duration = Duration::from_secs(5);
/// A sample older than this says nothing about the host now.
pub const SAMPLE_MAX_AGE_MS: u64 = 90_000;
/// How long a reserved seat stays held when nobody releases it.
pub const SEAT_LEASE_TTL: Duration = Duration::from_secs(30);
const BYTES_PER_GIB: u64 = 1_073_741_824;

/// The operating system's normalized memory pressure, as the daemon's sampler reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryPressure {
    Nominal,
    Warning,
    Critical,
}

/// The fields of a host's resource snapshot (`GET /api/v1/resources`, `AgentOp::HostResources`)
/// placement reads. Unknown fields are ignored; a metric the host could not read is `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSample {
    pub sampled_at_ms: u64,
    pub cpu_count: u32,
    #[serde(default)]
    pub cpu_idle_ratio: Option<f64>,
    /// An older host reports only utilization; its complement is the idle share.
    #[serde(default)]
    pub cpu_utilization: Option<f64>,
    /// Carried for display; never a placement input.
    #[serde(default)]
    pub load_average_1m: Option<f64>,
    #[serde(default)]
    pub memory_pressure: Option<MemoryPressure>,
    #[serde(default)]
    pub memory_total_bytes: Option<u64>,
    #[serde(default)]
    pub memory_used_bytes: Option<u64>,
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    /// Cores a heavy workload window holds on the host.
    #[serde(default)]
    pub held_cores: f64,
}

impl ResourceSample {
    /// Idle CPU share, `0.0..=1.0`.
    pub fn idle_ratio(&self) -> Option<f64> {
        self.cpu_idle_ratio
            .or_else(|| self.cpu_utilization.map(|busy| 1.0 - busy))
            .filter(|idle| idle.is_finite())
            .map(|idle| idle.clamp(0.0, 1.0))
    }

    /// Free memory as a percent of the total.
    pub fn memory_free_pct(&self) -> Option<u32> {
        let total = self.memory_total_bytes.filter(|total| *total > 0)?;
        let used = self.memory_used_bytes?.min(total);
        Some(((total - used).saturating_mul(100) / total) as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlacementReject {
    StaleSample,
    InsufficientDisk,
    CriticalMemoryPressure,
    NoOpenSeats,
    /// The host did not answer its list or its resource read in time.
    Unreachable,
    /// The host answered with something that is not a resource sample.
    InvalidSample,
}

impl PlacementReject {
    pub fn code(self) -> &'static str {
        match self {
            Self::StaleSample => "STALE_SAMPLE",
            Self::InsufficientDisk => "INSUFFICIENT_DISK",
            Self::CriticalMemoryPressure => "CRITICAL_MEMORY_PRESSURE",
            Self::NoOpenSeats => "NO_OPEN_SEATS",
            Self::Unreachable => "UNREACHABLE",
            Self::InvalidSample => "INVALID_SAMPLE",
        }
    }
}

/// Agents one host runs at once: one and a half per core, never fewer than four.
pub fn seat_cap(cpu_count: u32) -> u32 {
    ((cpu_count as f64) * 1.5).floor().max(4.0) as u32
}

/// `min(cores * idle, cores - held) + 2 * open_seats`, or why the host takes no lane now.
/// The load average is never read: a host with idle CPU and healthy memory and disk is
/// admitted whatever its run queue says. A host that cannot measure its disk is not known to
/// have room, so it is refused as short of disk.
pub fn score(
    snapshot: &ResourceSample,
    working_agents: u32,
    held_cores: f64,
    now_ms: u64,
    disk_free_min_gb: u64,
) -> Result<f64, PlacementReject> {
    // A sample stamped further ahead than the staleness window is clock skew, not fresh data.
    if now_ms.saturating_sub(snapshot.sampled_at_ms) > SAMPLE_MAX_AGE_MS
        || snapshot.sampled_at_ms > now_ms.saturating_add(SAMPLE_MAX_AGE_MS)
    {
        return Err(PlacementReject::StaleSample);
    }
    let floor = disk_free_min_gb.saturating_mul(BYTES_PER_GIB);
    if snapshot.disk_free_bytes.is_none_or(|free| free < floor) {
        return Err(PlacementReject::InsufficientDisk);
    }
    if snapshot.memory_pressure == Some(MemoryPressure::Critical) {
        return Err(PlacementReject::CriticalMemoryPressure);
    }
    let cap = seat_cap(snapshot.cpu_count);
    if working_agents >= cap {
        return Err(PlacementReject::NoOpenSeats);
    }
    let cores = f64::from(snapshot.cpu_count);
    let idle = snapshot.idle_ratio().unwrap_or(0.0);
    let free_cores = (cores * idle).min((cores - held_cores).max(0.0));
    Ok(free_cores + 2.0 * f64::from(cap - working_agents))
}

#[derive(Debug)]
struct Reservation {
    id: u64,
    expires_at: Instant,
}

/// Seats handed to launches that have not shown up in their host's list yet. Every pick and
/// its reservation happen under one lock, so a seat is counted the moment it is promised.
#[derive(Debug)]
pub struct SeatReservationLedger {
    held: Mutex<(u64, HashMap<String, Vec<Reservation>>)>,
    ttl: Duration,
}

impl Default for SeatReservationLedger {
    fn default() -> Self {
        Self::with_ttl(SEAT_LEASE_TTL)
    }
}

static LEDGER: LazyLock<Arc<SeatReservationLedger>> =
    LazyLock::new(|| Arc::new(SeatReservationLedger::default()));

/// The hub's one ledger: every placement on this machine reserves against it.
pub fn seat_ledger() -> Arc<SeatReservationLedger> {
    Arc::clone(&LEDGER)
}

/// One candidate host's reading, gathered before the pick.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub host: String,
    pub sample: ResourceSample,
    pub working_agents: u32,
}

impl SeatReservationLedger {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            held: Mutex::new((0, HashMap::new())),
            ttl,
        }
    }

    fn live(reservations: &mut Vec<Reservation>, now: Instant) -> u32 {
        reservations.retain(|reservation| reservation.expires_at > now);
        reservations.len() as u32
    }

    /// Live reservations on `host`.
    pub fn reserved(&self, host: &str) -> u32 {
        let mut held = self.held.lock().expect("seat ledger");
        held.1
            .get_mut(host)
            .map_or(0, |reservations| Self::live(reservations, Instant::now()))
    }

    /// Scores every candidate with its reserved seats counted as working, reserves one seat on
    /// the best, and reports why each other host was refused. Ties keep the listed order.
    pub fn place(
        self: &Arc<Self>,
        candidates: &[Candidate],
        now_ms: u64,
        disk_free_min_gb: u64,
    ) -> (Option<SeatReservation>, Vec<(String, PlacementReject)>) {
        let now = Instant::now();
        let mut held = self.held.lock().expect("seat ledger");
        let mut rejected = Vec::new();
        let mut best: Option<(&Candidate, f64)> = None;
        for candidate in candidates {
            let reserved = held
                .1
                .get_mut(&candidate.host)
                .map_or(0, |reservations| Self::live(reservations, now));
            let working = candidate.working_agents.saturating_add(reserved);
            match score(
                &candidate.sample,
                working,
                candidate.sample.held_cores,
                now_ms,
                disk_free_min_gb,
            ) {
                Ok(value) if best.is_none_or(|(_, top)| value > top) => {
                    best = Some((candidate, value))
                }
                Ok(_) => {}
                Err(reason) => rejected.push((candidate.host.clone(), reason)),
            }
        }
        let Some((winner, top_score)) = best else {
            return (None, rejected);
        };
        held.0 += 1;
        let id = held.0;
        held.1
            .entry(winner.host.clone())
            .or_default()
            .push(Reservation {
                id,
                expires_at: now + self.ttl,
            });
        let reservation = SeatReservation {
            ledger: Arc::clone(self),
            host: winner.host.clone(),
            id,
            score: top_score,
        };
        (Some(reservation), rejected)
    }

    fn release(&self, host: &str, id: u64) {
        let mut held = self.held.lock().expect("seat ledger");
        if let Some(reservations) = held.1.get_mut(host) {
            reservations.retain(|reservation| reservation.id != id);
            if reservations.is_empty() {
                held.1.remove(host);
            }
        }
    }
}

/// One promised seat. Drop it once the launched pane registers on the host (it is counted by
/// the host's own list from then on) or once the launch failed; unreleased, it lapses after
/// the ledger's TTL.
#[derive(Debug)]
pub struct SeatReservation {
    ledger: Arc<SeatReservationLedger>,
    host: String,
    id: u64,
    score: f64,
}

impl SeatReservation {
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn score(&self) -> f64 {
        self.score
    }
}

impl Drop for SeatReservation {
    fn drop(&mut self) {
        self.ledger.release(&self.host, self.id);
    }
}

/// Agents in the `working` state in one agent-control list answer.
pub fn working_agents(list: &Value) -> u64 {
    list.get("sessions")
        .and_then(Value::as_array)
        .map_or(0, |sessions| {
            sessions
                .iter()
                .filter(|session| session.get("state").and_then(Value::as_str) == Some("working"))
                .count() as u64
        })
}

/// True when every done signal can be checked without this machine's files: file and
/// command signals read the lane's checkout, which a remote lane does not have here.
pub fn portable(done_signals: &str) -> bool {
    parse_signals(done_signals).is_ok_and(|signals| {
        signals
            .iter()
            .all(|signal| !matches!(signal, DoneSignal::File { .. } | DoneSignal::Command { .. }))
    })
}

/// The outcome of one placement: the reserved seat on the winner, if any, and why every
/// refused host was refused.
#[derive(Debug)]
pub struct PlacementOutcome {
    pub reservation: Option<SeatReservation>,
    pub rejected: Vec<(String, PlacementReject)>,
}

async fn read_host(control: &dyn AgentControl, host: &str) -> Result<Candidate, PlacementReject> {
    let both = async {
        tokio::join!(
            control.execute(Some(host), AgentOp::List),
            control.execute(Some(host), AgentOp::HostResources),
        )
    };
    let Ok((Ok(list), Ok(resources))) = tokio::time::timeout(HOST_TIMEOUT, both).await else {
        return Err(PlacementReject::Unreachable);
    };
    let sample = serde_json::from_value::<ResourceSample>(resources)
        .map_err(|_| PlacementReject::InvalidSample)?;
    Ok(Candidate {
        host: host.to_owned(),
        sample,
        working_agents: u32::try_from(working_agents(&list)).unwrap_or(u32::MAX),
    })
}

/// The best-scoring host, its seat reserved on `ledger`. Each host is read with a bounded
/// timeout; unreachable and refused hosts are reported, never chosen.
pub async fn idle_host(
    control: &dyn AgentControl,
    hosts: &[String],
    ledger: &Arc<SeatReservationLedger>,
    now_ms: u64,
    disk_free_min_gb: u64,
) -> PlacementOutcome {
    let mut candidates = Vec::with_capacity(hosts.len());
    let mut unread = Vec::new();
    for host in hosts {
        match read_host(control, host).await {
            Ok(candidate) => candidates.push(candidate),
            Err(reason) => unread.push((host.clone(), reason)),
        }
    }
    let (reservation, mut rejected) = ledger.place(&candidates, now_ms, disk_free_min_gb);
    unread.append(&mut rejected);
    for (host, reason) in &unread {
        tracing::info!(host = %host, reason = reason.code(), "paired host skipped for lane placement");
    }
    PlacementOutcome {
        reservation,
        rejected: unread,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::RecordingControl;
    use serde_json::json;

    const NOW: u64 = 10_000_000;
    const GIB: u64 = BYTES_PER_GIB;

    fn healthy(cpu_count: u32) -> ResourceSample {
        ResourceSample {
            sampled_at_ms: NOW,
            cpu_count,
            cpu_idle_ratio: Some(0.9),
            memory_pressure: Some(MemoryPressure::Nominal),
            memory_total_bytes: Some(64 * GIB),
            memory_used_bytes: Some(16 * GIB),
            disk_free_bytes: Some(200 * GIB),
            ..ResourceSample::default()
        }
    }

    #[test]
    fn only_host_independent_signals_are_portable() {
        assert!(portable("merged owner/repo#12"));
        assert!(!portable("file marker"));
        assert!(!portable("merged owner/repo#12, file marker"));
        assert!(!portable("not a signal"));
    }

    #[test]
    fn the_seat_cap_is_one_and_a_half_per_core_and_at_least_four() {
        assert_eq!(seat_cap(1), 4);
        assert_eq!(seat_cap(2), 4);
        assert_eq!(seat_cap(3), 4);
        assert_eq!(seat_cap(4), 6);
        assert_eq!(seat_cap(5), 7);
        assert_eq!(seat_cap(16), 24);
    }

    #[test]
    fn score_is_free_cores_plus_twice_the_open_seats() {
        // 8 cores at 90% idle, 2 held: min(7.2, 6) + 2 * (12 - 3).
        let value = score(&healthy(8), 3, 2.0, NOW, 50).unwrap();
        assert!((value - (6.0 + 18.0)).abs() < 1e-9, "{value}");
        // Nothing held: the idle cores bound it.
        let value = score(&healthy(8), 0, 0.0, NOW, 50).unwrap();
        assert!((value - (7.2 + 24.0)).abs() < 1e-9, "{value}");
        // More held than the host has never goes negative.
        let value = score(&healthy(4), 0, 9.0, NOW, 50).unwrap();
        assert!((value - 12.0).abs() < 1e-9, "{value}");
        // An older host's utilization stands in for the idle share.
        let older = ResourceSample {
            cpu_idle_ratio: None,
            cpu_utilization: Some(0.75),
            ..healthy(8)
        };
        let value = score(&older, 0, 0.0, NOW, 50).unwrap();
        assert!((value - (2.0 + 24.0)).abs() < 1e-9, "{value}");
    }

    #[test]
    fn a_high_load_average_with_idle_cpu_is_still_admitted() {
        let busy_queue = ResourceSample {
            load_average_1m: Some(99.0),
            ..healthy(8)
        };
        assert_eq!(
            score(&busy_queue, 0, 0.0, NOW, 50),
            score(&healthy(8), 0, 0.0, NOW, 50)
        );
        assert!(score(&busy_queue, 0, 0.0, NOW, 50).is_ok());
    }

    #[test]
    fn stale_low_disk_critical_memory_and_full_hosts_are_refused() {
        let stale = ResourceSample {
            sampled_at_ms: NOW - 90_001,
            ..healthy(8)
        };
        assert_eq!(
            score(&stale, 0, 0.0, NOW, 50),
            Err(PlacementReject::StaleSample)
        );
        let edge = ResourceSample {
            sampled_at_ms: NOW - 90_000,
            ..healthy(8)
        };
        assert!(
            score(&edge, 0, 0.0, NOW, 50).is_ok(),
            "exactly 90 s is still fresh"
        );
        let future = ResourceSample {
            sampled_at_ms: NOW + 90_001,
            ..healthy(8)
        };
        assert_eq!(
            score(&future, 0, 0.0, NOW, 50),
            Err(PlacementReject::StaleSample)
        );
        let skew_edge = ResourceSample {
            sampled_at_ms: NOW + 90_000,
            ..healthy(8)
        };
        assert!(
            score(&skew_edge, 0, 0.0, NOW, 50).is_ok(),
            "90 s of clock skew is tolerated"
        );

        let low_disk = ResourceSample {
            disk_free_bytes: Some(50 * GIB - 1),
            ..healthy(8)
        };
        assert_eq!(
            score(&low_disk, 0, 0.0, NOW, 50),
            Err(PlacementReject::InsufficientDisk)
        );
        let no_disk = ResourceSample {
            disk_free_bytes: None,
            ..healthy(8)
        };
        assert_eq!(
            score(&no_disk, 0, 0.0, NOW, 50),
            Err(PlacementReject::InsufficientDisk)
        );

        let critical = ResourceSample {
            memory_pressure: Some(MemoryPressure::Critical),
            ..healthy(8)
        };
        assert_eq!(
            score(&critical, 0, 0.0, NOW, 50),
            Err(PlacementReject::CriticalMemoryPressure)
        );
        let warning = ResourceSample {
            memory_pressure: Some(MemoryPressure::Warning),
            ..healthy(8)
        };
        assert!(score(&warning, 0, 0.0, NOW, 50).is_ok());

        assert_eq!(
            score(&healthy(8), 12, 0.0, NOW, 50),
            Err(PlacementReject::NoOpenSeats)
        );
        assert!(score(&healthy(8), 11, 0.0, NOW, 50).is_ok());
    }

    #[test]
    fn a_daemon_snapshot_parses_as_a_sample() {
        let wire = json!({
            "sampledAtMs": NOW, "platform": "linux", "cpuCount": 8, "cpuUtilization": 0.25,
            "cpuIdleRatio": 0.75, "loadAverage1m": 99.0, "memoryPressure": "Warning",
            "memoryTotalBytes": 100, "memoryUsedBytes": 40, "diskFreeBytes": 5, "sessions": [],
            "unavailable": [], "heldCores": 4.0
        });
        let sample: ResourceSample = serde_json::from_value(wire).unwrap();
        assert_eq!(sample.memory_pressure, Some(MemoryPressure::Warning));
        assert_eq!(sample.held_cores, 4.0);
        assert_eq!(sample.memory_free_pct(), Some(60));
        assert_eq!(sample.idle_ratio(), Some(0.75));
        // A host that could not read its pressure leaves the field out.
        let sample: ResourceSample = serde_json::from_value(
            json!({"sampledAtMs": 1, "cpuCount": 2, "unavailable": ["memory_pressure"]}),
        )
        .unwrap();
        assert_eq!(sample.memory_pressure, None);
    }

    fn candidate(host: &str, working_agents: u32) -> Candidate {
        // 2 cores: 4 seats.
        Candidate {
            host: host.into(),
            sample: healthy(2),
            working_agents,
        }
    }

    #[test]
    fn concurrent_placements_never_share_the_last_seat_on_a_host() {
        let ledger = Arc::new(SeatReservationLedger::default());
        let candidates = vec![candidate("mac", 3), candidate("linux", 3)];
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let placed: Vec<String> = std::thread::scope(|scope| {
            let launches: Vec<_> = (0..2)
                .map(|_| {
                    let (ledger, candidates, barrier) = (
                        Arc::clone(&ledger),
                        candidates.clone(),
                        Arc::clone(&barrier),
                    );
                    scope.spawn(move || {
                        barrier.wait();
                        let (reservation, _) = ledger.place(&candidates, NOW, 50);
                        // Held until both picked: the seat stays promised while the pane launches.
                        let reservation = reservation.expect("one seat each");
                        barrier.wait();
                        reservation.host().to_owned()
                    })
                })
                .collect();
            launches
                .into_iter()
                .map(|launch| launch.join().unwrap())
                .collect()
        });
        let mut hosts = placed.clone();
        hosts.sort();
        assert_eq!(
            hosts,
            vec!["linux".to_owned(), "mac".to_owned()],
            "{placed:?}"
        );
        assert_eq!(
            ledger.reserved("mac") + ledger.reserved("linux"),
            0,
            "dropped seats are released"
        );

        // With both last seats promised, a third placement finds none.
        let (first, _) = ledger.place(&candidates, NOW, 50);
        let (second, _) = ledger.place(&candidates, NOW, 50);
        let (third, rejected) = ledger.place(&candidates, NOW, 50);
        assert!(first.is_some() && second.is_some() && third.is_none());
        assert_eq!(
            rejected,
            vec![
                ("mac".to_owned(), PlacementReject::NoOpenSeats),
                ("linux".to_owned(), PlacementReject::NoOpenSeats),
            ]
        );
        drop(first);
        assert!(
            ledger.place(&candidates, NOW, 50).0.is_some(),
            "a released seat is free again"
        );
    }

    #[test]
    fn an_unreleased_reservation_lapses_after_its_ttl() {
        let ledger = Arc::new(SeatReservationLedger::with_ttl(Duration::ZERO));
        let candidates = vec![candidate("mac", 3)];
        let held = ledger.place(&candidates, NOW, 50).0.expect("a seat");
        assert_eq!(ledger.reserved("mac"), 0, "a zero TTL lapses at once");
        assert!(ledger.place(&candidates, NOW, 50).0.is_some());
        drop(held);
    }

    /// Answers each host's list and resource read from a table; a host missing from it fails.
    struct FleetControl {
        hosts: HashMap<String, (Value, Value)>,
    }

    #[async_trait::async_trait]
    impl AgentControl for FleetControl {
        async fn execute(&self, host_id: Option<&str>, op: AgentOp) -> crate::error::Result<Value> {
            let (list, resources) = self
                .hosts
                .get(host_id.unwrap_or_default())
                .ok_or_else(|| crate::error::HubError::message("host down"))?;
            Ok(match op {
                AgentOp::List => list.clone(),
                AgentOp::HostResources => resources.clone(),
                other => panic!("placement sent {other:?}"),
            })
        }
    }

    fn sessions(working: usize) -> Value {
        json!({"sessions": (0..working).map(|_| json!({"state": "working"})).collect::<Vec<_>>()})
    }

    #[tokio::test]
    async fn idle_host_scores_fresh_samples_and_reports_why_hosts_were_skipped() {
        let mut hosts = HashMap::new();
        hosts.insert(
            "busy".to_owned(),
            (sessions(3), serde_json::to_value(healthy(2)).unwrap()),
        );
        hosts.insert(
            "roomy".to_owned(),
            (sessions(0), serde_json::to_value(healthy(8)).unwrap()),
        );
        let stale = ResourceSample {
            sampled_at_ms: NOW - 90_001,
            ..healthy(16)
        };
        hosts.insert(
            "stale".to_owned(),
            (sessions(0), serde_json::to_value(stale).unwrap()),
        );
        hosts.insert("garbled".to_owned(), (sessions(0), json!({"sessions": []})));
        let control = FleetControl { hosts };
        let ledger = Arc::new(SeatReservationLedger::default());
        let names: Vec<String> = ["down", "busy", "stale", "garbled", "roomy"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let outcome = idle_host(&control, &names, &ledger, NOW, 50).await;
        let reservation = outcome.reservation.expect("a host has room");
        assert_eq!(reservation.host(), "roomy");
        assert_eq!(ledger.reserved("roomy"), 1);
        // Unreadable hosts are reported first, then the ones the scorer refused.
        assert_eq!(
            outcome.rejected,
            vec![
                ("down".to_owned(), PlacementReject::Unreachable),
                ("garbled".to_owned(), PlacementReject::InvalidSample),
                ("stale".to_owned(), PlacementReject::StaleSample),
            ]
        );
        drop(reservation);
        assert_eq!(ledger.reserved("roomy"), 0);
    }

    #[tokio::test]
    async fn a_failed_host_is_skipped_and_a_full_host_is_never_chosen() {
        let control = RecordingControl::default();
        *control.result.lock().unwrap() = json!({"sessions": [
            {"state": "working"}, {"state": "idle"}, {"state": "working"}
        ]});
        control.fail_hosts.lock().unwrap().insert("down".into());
        let full = ResourceSample {
            memory_pressure: Some(MemoryPressure::Critical),
            ..healthy(2)
        };
        *control.host_resources.lock().unwrap() = Some(serde_json::to_value(full).unwrap());
        let hosts = vec!["down".to_owned(), "busy".to_owned()];
        let ledger = Arc::new(SeatReservationLedger::default());
        let outcome = idle_host(&control, &hosts, &ledger, NOW, 50).await;
        assert!(outcome.reservation.is_none());
        assert_eq!(
            outcome.rejected,
            vec![
                ("down".to_owned(), PlacementReject::Unreachable),
                ("busy".to_owned(), PlacementReject::CriticalMemoryPressure),
            ]
        );
        assert_eq!(working_agents(&json!({})), 0);
    }
}
