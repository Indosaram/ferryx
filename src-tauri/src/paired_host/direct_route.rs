//! Per-host direct (P2P) route cache.
//!
//! The relay is always the default and is never delayed by a direct attempt:
//! callers read [`DirectRoutes::origin_for`] synchronously and get `None`
//! (use the relay) unless a verified direct connection is already published.
//! Attempts run in the background (see `direct_connect`); a lost connection is
//! marked `Disconnected` synchronously from its `closed()` watcher, which also
//! drops the loopback adapter, so the next request goes back to the relay. A path
//! that goes silent is closed by the client's liveness watch
//! (`direct::quic::spawn_liveness_watch`), so it takes the same way out.
use super::direct::datagram::{DatagramMux, DirectDatagramPeer};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Retry backoff after a failed attempt or a lost connection.
pub const RETRY_BASE: Duration = Duration::from_secs(10);
pub const RETRY_MAX: Duration = Duration::from_secs(300);
/// A direct route has to stay up this long, counted from the attempt that published it, before
/// its loss starts a fresh backoff run. A path that dies sooner keeps its streak, so it is
/// re-punched after 10 s, 20 s, 40 s... instead of every 10 s for as long as it keeps dying.
/// Every re-punch moves the open terminals: input sent while they move is refused, and the
/// host may hand their size back to its own desktop.
pub const DIRECT_STABLE_HOLD: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteState {
    Relay,
    Attempting,
    Direct { origin: String },
    Ssh,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteEvent {
    pub host_id: String,
    pub epoch: u64,
    pub state: RouteState,
}

/// Longest [`DirectGuard::shutdown`] waits for the endpoint to drain after the close.
pub const CLOSE_FLUSH_BUDGET: Duration = Duration::from_secs(1);

/// Owns everything a live direct route keeps alive. Dropping it aborts the
/// loopback adapter and watcher tasks and closes the QUIC connection/endpoint;
/// a bare `JoinHandle` drop would only detach them.
#[derive(Default)]
pub struct DirectGuard {
    tasks: Vec<tokio::task::AbortHandle>,
    connection: Option<quinn::Connection>,
    endpoint: Option<quinn::Endpoint>,
    datagram_mux: Option<Arc<DatagramMux>>,
}

impl DirectGuard {
    pub fn new(connection: quinn::Connection, endpoint: quinn::Endpoint) -> Self {
        Self {
            tasks: Vec::new(),
            connection: Some(connection),
            endpoint: Some(endpoint),
            datagram_mux: None,
        }
    }
    pub fn track(&mut self, task: tokio::task::AbortHandle) {
        self.tasks.push(task);
    }
    /// Attaches the mux fed by this connection's datagram reader (track the reader too).
    pub fn with_datagram_mux(mut self, mux: Arc<DatagramMux>) -> Self {
        self.datagram_mux = Some(mux);
        self
    }
    /// Closes the route like a drop, then waits (at most [`CLOSE_FLUSH_BUDGET`]) until the
    /// endpoint has sent its CONNECTION_CLOSE. The host frees the peer's session slot when that
    /// close arrives; a process that exits right after a plain drop never sends it, so the host
    /// keeps the slot until the QUIC idle timeout and back-to-back offers hit its 429.
    pub async fn shutdown(self) {
        let endpoint = self.endpoint.clone();
        drop(self);
        if let Some(endpoint) = endpoint {
            let _ = tokio::time::timeout(CLOSE_FLUSH_BUDGET, endpoint.wait_idle()).await;
        }
    }
    /// `None` without a connection or a datagram mux.
    pub fn datagram_peer(&self) -> Option<DirectDatagramPeer> {
        Some(DirectDatagramPeer {
            connection: self.connection.clone()?,
            mux: Arc::clone(self.datagram_mux.as_ref()?),
        })
    }
}

impl Drop for DirectGuard {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some(mux) = &self.datagram_mux {
            mux.clear();
        }
        if let Some(connection) = &self.connection {
            connection.close(quinn::VarInt::from_u32(0), b"route closed");
        }
        if let Some(endpoint) = &self.endpoint {
            endpoint.close(quinn::VarInt::from_u32(0), b"route closed");
        }
    }
}

struct Entry {
    state: RouteState,
    epoch: u64,
    failures: u32,
    retry_at: Option<Instant>,
    /// When the current (or last) attempt began; a lost route's age is measured from here.
    attempted_at: Option<Instant>,
    guard: Option<DirectGuard>,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            state: RouteState::Relay,
            epoch: 0,
            failures: 0,
            retry_at: None,
            attempted_at: None,
            guard: None,
        }
    }
}

impl Entry {
    /// Drops the retry backoff of a host that is not on a direct route or mid-attempt.
    fn forget_backoff(&mut self) {
        if !matches!(
            self.state,
            RouteState::Direct { .. } | RouteState::Attempting
        ) {
            self.failures = 0;
            self.retry_at = None;
        }
    }
}

#[derive(Clone)]
pub struct DirectRoutes {
    entries: Arc<Mutex<HashMap<String, Entry>>>,
    events: broadcast::Sender<RouteEvent>,
    metrics: Arc<super::direct_metrics::DirectPathMetrics>,
    // Never reused, even across reset(), so a stale attempt cannot publish.
    next_epoch: Arc<std::sync::atomic::AtomicU64>,
    // True only for GLOBAL_DIRECT_ROUTES so isolated test instances never touch GLOBAL_RELAY_MUXES.
    notify_mux: bool,
}

impl Default for DirectRoutes {
    fn default() -> Self {
        Self::new()
    }
}

pub static GLOBAL_DIRECT_ROUTES: LazyLock<DirectRoutes> = LazyLock::new(|| {
    let mut routes =
        DirectRoutes::with_metrics(Arc::clone(&super::direct_metrics::GLOBAL_DIRECT_METRICS));
    routes.notify_mux = true;
    routes
});

/// Woken by [`DirectRoutes::clear_backoff_all`]; direct workers wait on it next to their backoff.
pub static NETWORK_CHANGED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Bumped by every network change before [`NETWORK_CHANGED`] wakes the waiters. A worker that
/// was negotiating (not waiting) when the change came reads a newer value at its next wait, so
/// `notify_waiters`, which leaves no permit behind, cannot lose the change for it.
static NETWORK_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The current network epoch, the starting point for [`sleep_unless_network_changed`].
pub fn network_epoch() -> u64 {
    NETWORK_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// Waits out `delay` unless the network changed since the epoch in `seen`, whether the change
/// came before this call or during the wait. Returns `true` (with `seen` moved to the current
/// epoch) when it did, `false` when the whole delay elapsed.
pub async fn sleep_unless_network_changed(delay: Duration, seen: &mut u64) -> bool {
    let notified = NETWORK_CHANGED.notified();
    tokio::pin!(notified);
    // Registered before the epoch is read, so a change between the read and the wait still
    // wakes this waiter.
    notified.as_mut().enable();
    let current = network_epoch();
    if current != *seen {
        *seen = current;
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = notified => {
            *seen = network_epoch();
            true
        }
    }
}

/// Waits until the network epoch advances past `seen` (whether the change happened before this
/// call or during the wait) and updates `seen` to the current epoch.
pub async fn wait_network_change(seen: &mut u64) {
    let notified = NETWORK_CHANGED.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let current = network_epoch();
    if current != *seen {
        *seen = current;
        return;
    }
    notified.await;
    *seen = network_epoch();
}

pub(crate) fn backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(6);
    (RETRY_BASE * (1u32 << shift)).min(RETRY_MAX)
}

impl DirectRoutes {
    pub fn new() -> Self {
        Self::with_metrics(Arc::default())
    }

    /// A cache whose route transitions and attempt outcomes are recorded into `metrics`.
    pub fn with_metrics(metrics: Arc<super::direct_metrics::DirectPathMetrics>) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            events,
            metrics,
            next_epoch: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            notify_mux: false,
        }
    }

    pub fn metrics(&self) -> &Arc<super::direct_metrics::DirectPathMetrics> {
        &self.metrics
    }

    /// Subscribe BEFORE triggering an attempt to observe every transition.
    pub fn subscribe(&self) -> broadcast::Receiver<RouteEvent> {
        self.events.subscribe()
    }

    fn emit(&self, host_id: &str, epoch: u64, state: RouteState) {
        self.metrics.record_route(host_id, &state);
        let _ = self.events.send(RouteEvent {
            host_id: host_id.to_owned(),
            epoch,
            state,
        });
    }

    pub fn state(&self, host_id: &str) -> RouteState {
        self.entries
            .lock()
            .get(host_id)
            .map(|e| e.state.clone())
            .unwrap_or(RouteState::Relay)
    }

    /// The loopback adapter origin if a verified direct route is live.
    pub fn origin_for(&self, host_id: &str) -> Option<String> {
        match self.entries.lock().get(host_id).map(|e| &e.state) {
            Some(RouteState::Direct { origin }) => Some(origin.clone()),
            _ => None,
        }
    }

    /// Origin plus the epoch that published it; failures must report that epoch
    /// so a stale request cannot tear down a newer route.
    pub fn direct_for(&self, host_id: &str) -> Option<(String, u64)> {
        match self.entries.lock().get(host_id) {
            Some(Entry {
                state: RouteState::Direct { origin },
                epoch,
                ..
            }) => Some((origin.clone(), *epoch)),
            _ => None,
        }
    }

    /// Datagram access to the live direct route, only for the epoch the caller resolved.
    pub fn datagram_handle(&self, host_id: &str, epoch: u64) -> Option<DirectDatagramPeer> {
        match self.entries.lock().get(host_id) {
            Some(Entry {
                state: RouteState::Direct { .. },
                epoch: current,
                guard: Some(guard),
                ..
            }) if *current == epoch => guard.datagram_peer(),
            _ => None,
        }
    }

    /// True when this host is parked inside a retry backoff window.
    ///
    /// An attempt in flight or an already direct route is *not* backoff: a caller
    /// that waits on those may still be promoted. A host with no entry is not in
    /// backoff either, so a cold host keeps its legitimate first-attempt wait
    /// (its state reads as `Relay` before any attempt starts).
    pub fn in_backoff(&self, host_id: &str, now: Instant) -> bool {
        self.entries.lock().get(host_id).is_some_and(|entry| {
            !matches!(
                entry.state,
                RouteState::Attempting | RouteState::Direct { .. }
            ) && entry.retry_at.is_some_and(|at| at > now)
        })
    }

    /// Claims the next attempt. `None` while one is running, already direct,
    /// or still inside the retry backoff window.
    pub fn begin_attempt(&self, host_id: &str, now: Instant) -> Option<u64> {
        let epoch = {
            let mut map = self.entries.lock();
            let entry = map.entry(host_id.to_owned()).or_default();
            if matches!(
                entry.state,
                RouteState::Attempting | RouteState::Direct { .. }
            ) {
                return None;
            }
            if entry.retry_at.is_some_and(|at| now < at) {
                return None;
            }
            entry.epoch = self
                .next_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            entry.state = RouteState::Attempting;
            entry.attempted_at = Some(now);
            entry.epoch
        };
        self.emit(host_id, epoch, RouteState::Attempting);
        Some(epoch)
    }

    /// Publishes a verified direct route. A stale epoch drops the guard. The failure streak is
    /// kept until the route proves stable ([`DIRECT_STABLE_HOLD`]), see `settle`.
    pub fn publish(&self, host_id: &str, epoch: u64, origin: String, guard: DirectGuard) -> bool {
        let stale = {
            let mut map = self.entries.lock();
            match map.get_mut(host_id) {
                Some(entry) if entry.epoch == epoch && entry.state == RouteState::Attempting => {
                    entry.state = RouteState::Direct {
                        origin: origin.clone(),
                    };
                    entry.retry_at = None;
                    entry.guard = Some(guard);
                    None
                }
                _ => Some(guard),
            }
        };
        if stale.is_some() {
            return false;
        }
        if self.notify_mux {
            super::relay_mux::clear_promote_backoff_for(host_id);
        }
        self.emit(host_id, epoch, RouteState::Direct { origin });
        true
    }

    /// An attempt did not produce a direct route: stay on the relay and back off.
    pub fn fail(&self, host_id: &str, epoch: u64, now: Instant) {
        if self.settle(host_id, epoch, now, RouteState::Relay, false) {
            self.emit(host_id, epoch, RouteState::Relay);
        }
    }

    /// Called synchronously from the connection's `closed()` watcher.
    pub fn mark_disconnected(&self, host_id: &str, epoch: u64, now: Instant) {
        if self.settle(host_id, epoch, now, RouteState::Disconnected, true) {
            if self.notify_mux {
                super::relay_mux::evict_direct_for_host(host_id);
            }
            self.emit(host_id, epoch, RouteState::Disconnected);
        }
    }

    pub fn record_active_transport(&self, host_id: &str, path: super::path_select::AttachPath) {
        use super::path_select::AttachPath;
        let (next, only_from_disconnected) = match path {
            AttachPath::SshForward => (RouteState::Ssh, false),
            AttachPath::Relay => (RouteState::Relay, false),
            // RouteState has no Lan/Tailscale variant (Direct is reserved for a QUIC loopback
            // route with a live origin and DirectGuard). When a prior QUIC route dropped into
            // Disconnected and attach recovered over LAN/Tailscale, clear Disconnected back to
            // the baseline non-direct state so the UI and metrics do not stay stuck on Offline.
            AttachPath::Lan | AttachPath::Tailscale => (RouteState::Relay, true),
            AttachPath::Direct => return,
        };
        let emitted = {
            let mut map = self.entries.lock();
            if only_from_disconnected {
                match map.get_mut(host_id) {
                    Some(entry) if entry.state == RouteState::Disconnected => {
                        entry.state = next.clone();
                        Some(entry.epoch)
                    }
                    _ => None,
                }
            } else {
                let entry = map.entry(host_id.to_owned()).or_default();
                if matches!(
                    entry.state,
                    RouteState::Direct { .. } | RouteState::Attempting
                ) {
                    None
                } else if entry.state != next {
                    entry.state = next.clone();
                    Some(entry.epoch)
                } else {
                    None
                }
            }
        };
        if let Some(epoch) = emitted {
            self.emit(host_id, epoch, next);
        }
    }

    /// Forgets the retry backoff of every host that is not on a direct route, keeping the routes
    /// themselves. Called when the network evidently changed (the relay control link came back
    /// after a drop, or `local_route` saw a new address): a hole punch that kept failing on the
    /// old network may succeed now, and a backoff of up to [`RETRY_MAX`] would otherwise keep the
    /// host on the relay that long.
    pub fn clear_backoff_all(&self) {
        {
            let mut map = self.entries.lock();
            for entry in map.values_mut() {
                entry.forget_backoff();
            }
        }
        NETWORK_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.notify_mux {
            super::relay_mux::clear_promote_backoff_all();
            super::relay_mux::probe_live_muxes_now();
        }
        // Workers sleeping out a backoff wake and retry now instead of finishing the old wait.
        NETWORK_CHANGED.notify_waiters();
    }

    /// Forgets one host's retry backoff, unless it is on a direct route or mid-attempt. Its
    /// worker calls this when it learns of a network change it missed while negotiating: the
    /// failure it just recorded may belong to the old network.
    pub fn clear_backoff(&self, host_id: &str) {
        if let Some(entry) = self.entries.lock().get_mut(host_id) {
            entry.forget_backoff();
        }
    }

    /// Drops any direct route (trust revoked, host forgotten, re-pair).
    pub fn reset(&self, host_id: &str) {
        let removed = self.entries.lock().remove(host_id);
        if let Some(entry) = removed {
            let was_direct = matches!(entry.state, RouteState::Direct { .. });
            drop(entry.guard);
            if was_direct && self.notify_mux {
                super::relay_mux::evict_direct_for_host(host_id);
            }
            self.emit(host_id, entry.epoch, RouteState::Relay);
        }
    }

    fn settle(
        &self,
        host_id: &str,
        epoch: u64,
        now: Instant,
        to: RouteState,
        from_direct: bool,
    ) -> bool {
        let guard = {
            let mut map = self.entries.lock();
            let Some(entry) = map.get_mut(host_id) else {
                return false;
            };
            let expected = if from_direct {
                matches!(entry.state, RouteState::Direct { .. })
            } else {
                entry.state == RouteState::Attempting
            };
            if entry.epoch != epoch || !expected {
                return false;
            }
            entry.state = to;
            let stable = from_direct
                && entry
                    .attempted_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= DIRECT_STABLE_HOLD);
            entry.failures = if stable {
                1
            } else {
                entry.failures.saturating_add(1)
            };
            entry.retry_at = Some(now + backoff(entry.failures));
            entry.guard.take()
        };
        // Drop outside the lock: closing the connection may run watcher code.
        drop(guard);
        true
    }
}

#[cfg(test)]
#[path = "direct_route_tests.rs"]
mod tests;
