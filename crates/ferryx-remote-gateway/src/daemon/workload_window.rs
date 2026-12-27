//! Heavy and quiet workload windows: a bounded, daemon-owned semaphore that serializes the
//! work that saturates a machine (`heavy`: a release build, a full test run) and holds back
//! low-priority background work (`quiet`) while it runs.
//!
//! A window is a lease. Its holder names it by the request id it acquired with; acquiring
//! again with the same request id is the heartbeat that renews it. A lease nobody renews
//! expires after its TTL, so a holder that exits without releasing (killed, crashed, lost its
//! socket) never pins the window. In-process holders get a [`WindowGuard`] that releases on drop.
//!
//! While a heavy window is held, the host reports [`heavy_held_cores`] as held to placement,
//! so lanes are not piled onto cores a build already owns, and quiet windows are not granted
//! ([`WorkloadWindowManager::quiet_paused`]).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::daemon::protocol::{
    WorkloadWindowAcquireReq, WorkloadWindowReleaseReq, WorkloadWindowResp,
};

pub const HEAVY_WINDOW: &str = "heavy";
pub const QUIET_WINDOW: &str = "quiet";
/// One heavy job at a time: two concurrent release builds on one host only make both slower.
pub const DEFAULT_HEAVY_CONCURRENCY: u32 = 1;
pub const DEFAULT_QUIET_CONCURRENCY: u32 = 4;
/// What a holder that names no TTL gets, and roughly three heartbeats' worth of slack.
pub const DEFAULT_TTL_MS: u64 = 30_000;
pub const MAX_TTL_MS: u64 = 10 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKind {
    Heavy,
    Quiet,
}

impl WindowKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            HEAVY_WINDOW => Some(Self::Heavy),
            QUIET_WINDOW => Some(Self::Quiet),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Heavy => HEAVY_WINDOW,
            Self::Quiet => QUIET_WINDOW,
        }
    }
}

/// Cores a held heavy window takes away from placement: half the machine, at least one.
pub fn heavy_held_cores(cpu_count: u32) -> f64 {
    f64::from((cpu_count / 2).max(1))
}

/// Unix milliseconds; injected so TTL expiry is tested without waiting.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowGrant {
    pub window_id: String,
    pub kind: WindowKind,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRefusal {
    /// Another lease holds the capacity; worth asking again after `retry_after_ms`.
    Busy {
        retry_after_ms: u64,
        reason: &'static str,
    },
    /// The request can never be granted as asked.
    Invalid(&'static str),
}

impl WindowRefusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Busy { reason, .. } | Self::Invalid(reason) => reason,
        }
    }
}

#[derive(Debug, Clone)]
struct Lease {
    kind: WindowKind,
    weight: u32,
    request_id: String,
    ttl_ms: u64,
    expires_at_ms: u64,
}

pub struct WorkloadWindowManager {
    leases: Mutex<HashMap<String, Lease>>,
    changed: Notify,
    heavy_capacity: u32,
    quiet_capacity: u32,
    clock: Clock,
}

impl Default for WorkloadWindowManager {
    fn default() -> Self {
        Self::with_limits(
            DEFAULT_HEAVY_CONCURRENCY,
            DEFAULT_QUIET_CONCURRENCY,
            Arc::new(wall_clock_ms),
        )
    }
}

static GLOBAL: LazyLock<Arc<WorkloadWindowManager>> =
    LazyLock::new(|| Arc::new(WorkloadWindowManager::default()));

/// The daemon's one manager: every window on this machine is counted against it.
pub fn global() -> &'static Arc<WorkloadWindowManager> {
    &GLOBAL
}

impl WorkloadWindowManager {
    pub fn with_limits(heavy_capacity: u32, quiet_capacity: u32, clock: Clock) -> Self {
        Self {
            leases: Mutex::new(HashMap::new()),
            changed: Notify::new(),
            heavy_capacity: heavy_capacity.max(1),
            quiet_capacity: quiet_capacity.max(1),
            clock,
        }
    }

    fn capacity(&self, kind: WindowKind) -> u32 {
        match kind {
            WindowKind::Heavy => self.heavy_capacity,
            WindowKind::Quiet => self.quiet_capacity,
        }
    }

    /// Drops every lease whose TTL ran out; wakes waiters when one did.
    fn expire(&self, leases: &mut HashMap<String, Lease>, now_ms: u64) {
        let before = leases.len();
        leases.retain(|_, lease| lease.expires_at_ms > now_ms);
        if leases.len() != before {
            self.changed.notify_waiters();
        }
    }

    /// Grants a window now or says why not. The same `request_id` renews its own lease (the
    /// heartbeat) and keeps its window id.
    pub fn try_acquire(
        &self,
        kind: WindowKind,
        request_id: &str,
        weight: u32,
        ttl_ms: u64,
    ) -> Result<WindowGrant, WindowRefusal> {
        if request_id.trim().is_empty() {
            return Err(WindowRefusal::Invalid("a window needs a request id"));
        }
        if weight == 0 {
            return Err(WindowRefusal::Invalid(
                "a window needs a weight of at least 1",
            ));
        }
        if ttl_ms == 0 {
            return Err(WindowRefusal::Invalid("a window needs a positive TTL"));
        }
        if weight > self.capacity(kind) {
            return Err(WindowRefusal::Invalid(
                "the weight exceeds the window's capacity",
            ));
        }
        let ttl_ms = ttl_ms.min(MAX_TTL_MS);
        let now_ms = (self.clock)();
        let mut leases = self.leases.lock();
        self.expire(&mut leases, now_ms);
        if let Some((window_id, lease)) = leases
            .iter_mut()
            .find(|(_, lease)| lease.request_id == request_id)
        {
            if lease.kind != kind {
                return Err(WindowRefusal::Invalid(
                    "this request id already holds another window kind",
                ));
            }
            lease.ttl_ms = ttl_ms;
            lease.expires_at_ms = now_ms.saturating_add(ttl_ms);
            return Ok(WindowGrant {
                window_id: window_id.clone(),
                kind,
                expires_at_ms: lease.expires_at_ms,
            });
        }
        let retry_after = |of: WindowKind| {
            leases
                .values()
                .filter(|lease| lease.kind == of)
                .map(|lease| lease.expires_at_ms.saturating_sub(now_ms))
                .min()
                .unwrap_or(0)
        };
        if kind == WindowKind::Quiet && leases.values().any(|lease| lease.kind == WindowKind::Heavy)
        {
            return Err(WindowRefusal::Busy {
                retry_after_ms: retry_after(WindowKind::Heavy),
                reason: "a heavy window is held; quiet work waits",
            });
        }
        let used: u32 = leases
            .values()
            .filter(|lease| lease.kind == kind)
            .map(|lease| lease.weight)
            .sum();
        if used.saturating_add(weight) > self.capacity(kind) {
            return Err(WindowRefusal::Busy {
                retry_after_ms: retry_after(kind),
                reason: "the window is full",
            });
        }
        let window_id = uuid::Uuid::new_v4().to_string();
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        leases.insert(
            window_id.clone(),
            Lease {
                kind,
                weight,
                request_id: request_id.to_string(),
                ttl_ms,
                expires_at_ms,
            },
        );
        Ok(WindowGrant {
            window_id,
            kind,
            expires_at_ms,
        })
    }

    /// Waits up to `wait` for a window, woken by every release and expiry. The returned guard
    /// releases the window when dropped.
    pub async fn acquire(
        self: &Arc<Self>,
        kind: WindowKind,
        weight: u32,
        ttl_ms: u64,
        wait: Duration,
    ) -> Result<WindowGuard, WindowRefusal> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let deadline = Instant::now() + wait;
        loop {
            // Registered before the check, so a release between the check and the wait wakes it.
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let refusal = match self.try_acquire(kind, &request_id, weight, ttl_ms) {
                Ok(grant) => {
                    return Ok(WindowGuard {
                        manager: Arc::clone(self),
                        window_id: grant.window_id,
                        kind,
                    });
                }
                Err(refusal @ WindowRefusal::Invalid(_)) => return Err(refusal),
                Err(refusal) => refusal,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(refusal);
            }
            let WindowRefusal::Busy { retry_after_ms, .. } = refusal else {
                return Err(refusal);
            };
            // The earliest expiry is the latest moment the capacity can change without a release.
            let expiry = Duration::from_millis(retry_after_ms.max(1)).min(remaining);
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(expiry) => {}
            }
        }
    }

    /// Renews a lease by id; `None` when it already expired or was released.
    pub fn heartbeat(&self, window_id: &str) -> Option<u64> {
        let now_ms = (self.clock)();
        let mut leases = self.leases.lock();
        self.expire(&mut leases, now_ms);
        let lease = leases.get_mut(window_id)?;
        lease.expires_at_ms = now_ms.saturating_add(lease.ttl_ms);
        Some(lease.expires_at_ms)
    }

    pub fn release(&self, window_id: &str) -> bool {
        let released = self.leases.lock().remove(window_id).is_some();
        if released {
            self.changed.notify_waiters();
        }
        released
    }

    /// Live leases of `kind`.
    pub fn active(&self, kind: WindowKind) -> usize {
        let now_ms = (self.clock)();
        let mut leases = self.leases.lock();
        self.expire(&mut leases, now_ms);
        leases.values().filter(|lease| lease.kind == kind).count()
    }

    /// Low-priority background work holds off while any heavy window is live.
    pub fn quiet_paused(&self) -> bool {
        self.active(WindowKind::Heavy) > 0
    }

    /// Cores placement must treat as taken on this host: [`heavy_held_cores`] while a heavy
    /// window is live, else none.
    pub fn held_cores(&self, cpu_count: u32) -> f64 {
        if self.quiet_paused() {
            heavy_held_cores(cpu_count)
        } else {
            0.0
        }
    }

    /// `DaemonRequest::WorkloadWindowAcquire`: `workload` names the window (`heavy` or
    /// `quiet`); re-sending the same request id is the heartbeat.
    pub fn handle_acquire(&self, request: &WorkloadWindowAcquireReq) -> WorkloadWindowResp {
        let refused = |retry_after_ms: Option<u64>, reason: &str| WorkloadWindowResp {
            request_id: request.request_id.clone(),
            granted: false,
            window_id: None,
            retry_after_ms,
            reason: Some(reason.to_string()),
        };
        let Some(kind) = WindowKind::parse(request.workload.trim()) else {
            return refused(None, "the workload must name the heavy or quiet window");
        };
        match self.try_acquire(kind, &request.request_id, request.weight, request.ttl_ms) {
            Ok(grant) => WorkloadWindowResp {
                request_id: request.request_id.clone(),
                granted: true,
                window_id: Some(grant.window_id),
                retry_after_ms: None,
                reason: None,
            },
            Err(WindowRefusal::Busy {
                retry_after_ms,
                reason,
            }) => refused(Some(retry_after_ms), reason),
            Err(WindowRefusal::Invalid(reason)) => refused(None, reason),
        }
    }

    /// `DaemonRequest::WorkloadWindowRelease`: `granted` reports whether a live lease was
    /// released; releasing an expired or unknown window is not an error.
    pub fn handle_release(&self, request: &WorkloadWindowReleaseReq) -> WorkloadWindowResp {
        let released = self.release(&request.window_id);
        WorkloadWindowResp {
            request_id: request.request_id.clone(),
            granted: released,
            window_id: Some(request.window_id.clone()),
            retry_after_ms: None,
            reason: (!released).then(|| "no live window with this id".to_string()),
        }
    }
}

/// An in-process window; dropping it releases the lease.
pub struct WindowGuard {
    manager: Arc<WorkloadWindowManager>,
    window_id: String,
    kind: WindowKind,
}

impl WindowGuard {
    pub fn window_id(&self) -> &str {
        &self.window_id
    }

    pub fn kind(&self) -> WindowKind {
        self.kind
    }
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        self.manager.release(&self.window_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn manual_clock(start: u64) -> (Arc<AtomicU64>, Clock) {
        let now = Arc::new(AtomicU64::new(start));
        let read = Arc::clone(&now);
        (now, Arc::new(move || read.load(Ordering::SeqCst)))
    }

    fn manager() -> (Arc<AtomicU64>, Arc<WorkloadWindowManager>) {
        let (now, clock) = manual_clock(1_000_000);
        (
            now,
            Arc::new(WorkloadWindowManager::with_limits(1, 2, clock)),
        )
    }

    #[tokio::test]
    async fn the_heavy_window_serializes_two_heavy_jobs() {
        let (_, windows) = manager();
        let first = windows
            .acquire(WindowKind::Heavy, 1, DEFAULT_TTL_MS, Duration::ZERO)
            .await
            .expect("the first heavy job runs");
        assert_eq!(windows.active(WindowKind::Heavy), 1);
        let busy = windows
            .acquire(WindowKind::Heavy, 1, DEFAULT_TTL_MS, Duration::ZERO)
            .await
            .err()
            .expect("a second heavy job does not run beside the first");
        assert!(matches!(busy, WindowRefusal::Busy { .. }), "{busy:?}");

        let second = windows.acquire(
            WindowKind::Heavy,
            1,
            DEFAULT_TTL_MS,
            Duration::from_secs(60),
        );
        tokio::pin!(second);
        assert!(
            futures_util::poll!(&mut second).is_pending(),
            "the second job waits"
        );
        assert_eq!(windows.active(WindowKind::Heavy), 1);
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the release wakes the waiter")
            .expect("the second heavy job runs after the first");
        assert_eq!(windows.active(WindowKind::Heavy), 1);
        assert_eq!(second.kind(), WindowKind::Heavy);
    }

    #[tokio::test]
    async fn dropping_the_lease_releases_the_window_and_its_held_cores() {
        let (_, windows) = manager();
        let guard = windows
            .acquire(WindowKind::Heavy, 1, DEFAULT_TTL_MS, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(windows.held_cores(16), 8.0);
        assert_eq!(windows.held_cores(1), 1.0, "at least one core");
        assert!(windows.quiet_paused());
        drop(guard);
        assert_eq!(windows.active(WindowKind::Heavy), 0);
        assert_eq!(windows.held_cores(16), 0.0);
        assert!(!windows.quiet_paused());
    }

    #[test]
    fn quiet_work_waits_while_a_heavy_window_is_held() {
        let (_, windows) = manager();
        let quiet = windows
            .try_acquire(WindowKind::Quiet, "q-1", 1, 5_000)
            .unwrap();
        let heavy = windows
            .try_acquire(WindowKind::Heavy, "h-1", 1, 5_000)
            .unwrap();
        let refused = windows
            .try_acquire(WindowKind::Quiet, "q-2", 1, 5_000)
            .unwrap_err();
        assert!(
            matches!(
                refused,
                WindowRefusal::Busy {
                    retry_after_ms: 5_000,
                    ..
                }
            ),
            "{refused:?}"
        );
        assert!(windows.release(&heavy.window_id));
        assert!(windows
            .try_acquire(WindowKind::Quiet, "q-2", 1, 5_000)
            .is_ok());
        assert!(windows.release(&quiet.window_id));
        assert!(
            !windows.release(&quiet.window_id),
            "a second release is a no-op"
        );
    }

    #[test]
    fn an_unrenewed_lease_expires_and_a_heartbeat_keeps_it() {
        let (now, windows) = manager();
        let first = windows
            .try_acquire(WindowKind::Heavy, "h-1", 1, 1_000)
            .unwrap();
        now.fetch_add(900, Ordering::SeqCst);
        // The same request id renews the same window: the holder's heartbeat.
        let renewed = windows
            .try_acquire(WindowKind::Heavy, "h-1", 1, 1_000)
            .unwrap();
        assert_eq!(renewed.window_id, first.window_id);
        now.fetch_add(900, Ordering::SeqCst);
        assert!(
            windows.heartbeat(&first.window_id).is_some(),
            "renewed 900 ms ago"
        );
        assert!(windows
            .try_acquire(WindowKind::Heavy, "h-2", 1, 1_000)
            .is_err());
        // A holder that exited stops renewing; its lease lapses after the TTL.
        now.fetch_add(1_001, Ordering::SeqCst);
        assert_eq!(windows.heartbeat(&first.window_id), None);
        assert!(windows
            .try_acquire(WindowKind::Heavy, "h-2", 1, 1_000)
            .is_ok());
    }

    #[test]
    fn requests_that_can_never_be_granted_are_refused_as_invalid() {
        let (_, windows) = manager();
        for (request_id, weight, ttl) in [
            ("", 1, 1_000),
            ("r", 0, 1_000),
            ("r", 1, 0),
            ("r", 2, 1_000),
        ] {
            assert!(
                matches!(
                    windows.try_acquire(WindowKind::Heavy, request_id, weight, ttl),
                    Err(WindowRefusal::Invalid(_))
                ),
                "{request_id:?} {weight} {ttl}"
            );
        }
        let quiet = windows
            .try_acquire(WindowKind::Quiet, "r", 1, 1_000)
            .unwrap();
        assert!(matches!(
            windows.try_acquire(WindowKind::Heavy, "r", 1, 1_000),
            Err(WindowRefusal::Invalid(_))
        ));
        assert!(windows.release(&quiet.window_id));
    }

    #[test]
    fn the_daemon_request_adapters_grant_renew_refuse_and_release() {
        let (_, windows) = manager();
        let acquire = |request_id: &str, workload: &str| WorkloadWindowAcquireReq {
            request_id: request_id.into(),
            workload: workload.into(),
            weight: 1,
            ttl_ms: 10_000,
        };
        let granted = windows.handle_acquire(&acquire("r-1", "heavy"));
        assert!(granted.granted);
        let window_id = granted.window_id.clone().unwrap();
        let renewed = windows.handle_acquire(&acquire("r-1", "heavy"));
        assert_eq!(renewed.window_id.as_deref(), Some(window_id.as_str()));
        let busy = windows.handle_acquire(&acquire("r-2", "heavy"));
        assert!(!busy.granted);
        assert_eq!(busy.retry_after_ms, Some(10_000));
        let unknown = windows.handle_acquire(&acquire("r-3", "build"));
        assert!(!unknown.granted && unknown.retry_after_ms.is_none());

        let release = WorkloadWindowReleaseReq {
            request_id: "r-1".into(),
            window_id: window_id.clone(),
        };
        assert!(windows.handle_release(&release).granted);
        assert!(!windows.handle_release(&release).granted);
        assert!(windows.handle_acquire(&acquire("r-2", "heavy")).granted);
    }
}
