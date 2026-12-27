//! A failed connection alone does not surrender predecessor ownership.
use super::LegacyPeer;
use std::collections::HashMap;
use std::future::Future;
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How long a "still there" (or "could not tell") answer for a predecessor pid is reused.
/// Absence is final and kept for the life of the process.
const PRESENT_TTL: Duration = Duration::from_secs(3);

/// The first and the longest pause before a predecessor that failed to list its sessions is asked
/// again. Every session listing (a GUI or remote client poll) used to dial it, so one unreachable
/// predecessor cost a socket attempt and a warning per listing.
const LISTING_RETRY_FIRST: Duration = Duration::from_secs(1);
const LISTING_RETRY_MAX: Duration = Duration::from_secs(30);
/// At most one "did not list its sessions" warning per predecessor in this interval; the ones in
/// between are counted and reported with the next.
const LISTING_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Whether a predecessor is due to be asked for its sessions, and whether its failure is logged.
#[derive(Debug, Default)]
pub(super) struct ListingHealth {
    failures: u32,
    retry_at: Option<Instant>,
    warned_at: Option<Instant>,
    suppressed: u64,
}

impl ListingHealth {
    fn due(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    /// Records a failed listing and schedules the next attempt. `Some(suppressed)` when this failure
    /// is to be logged, with the number of failures left unlogged since the previous warning.
    fn failed(&mut self, now: Instant) -> Option<u64> {
        let exponent = self.failures.min(16);
        self.failures = self.failures.saturating_add(1);
        let delay = LISTING_RETRY_FIRST
            .saturating_mul(1u32 << exponent)
            .min(LISTING_RETRY_MAX);
        self.retry_at = Some(now + delay);
        if self
            .warned_at
            .is_some_and(|at| now.saturating_duration_since(at) < LISTING_WARN_INTERVAL)
        {
            self.suppressed += 1;
            return None;
        }
        self.warned_at = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }

    /// Clears the backoff. True when the predecessor had been failing.
    fn succeeded(&mut self) -> bool {
        std::mem::take(self).failures > 0
    }
}

impl LegacyPeer {
    /// The predecessor's pid, from its socket name `legacy-<pid>-<n>.sock`.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.socket_path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("legacy-"))
            .and_then(|name| name.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
    }

    /// Whether [`Self::confirmed_dead`] has already proven this predecessor gone. Final: a process
    /// that was proven absent does not come back under the same socket.
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub(super) fn listing_due(&self, now: Instant) -> bool {
        self.listing.lock().due(now)
    }

    pub(super) fn listing_failed(&self, now: Instant) -> Option<u64> {
        self.listing.lock().failed(now)
    }

    pub(super) fn listing_succeeded(&self) -> bool {
        self.listing.lock().succeeded()
    }

    pub(crate) async fn confirmed_dead(&self) -> bool {
        if self.is_dead() {
            return true;
        }
        let dead = self.probe_dead().await;
        if dead {
            self.dead.store(true, Ordering::Release);
        }
        dead
    }

    async fn probe_dead(&self) -> bool {
        let Some(pid) = self.pid() else {
            return false;
        };
        let liveness = global_cache()
            .liveness(pid, Instant::now(), || probe_process(pid))
            .await;
        if liveness != Liveness::Absent {
            return false;
        }
        // An exited daemon removes its socket on the way out. With the process proven absent, a
        // socket path that no longer exists cannot be served by anyone, which is as final as a
        // refused connect; validating the missing node instead failed, and kept a dead predecessor
        // routed (and dialled on every session listing) for the life of this daemon.
        let path = self.socket_path().to_path_buf();
        let present = ferryx_foundation::blocking::run_blocking(move || {
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
                _ => crate::daemon::server::validate_runtime_socket_path(&path)
                    .map(|()| true)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal),
            }
        })
        .await;
        match present {
            Ok(false) => return true,
            Ok(true) => {}
            Err(_) => return false,
        }
        #[cfg(unix)]
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::net::UnixStream::connect(self.socket_path()),
        )
        .await;
        #[cfg(not(unix))]
        let connected = {
            let path = self.socket_path().to_path_buf();
            let port = ferryx_foundation::blocking::run_blocking(move || {
                let value = match std::fs::read_to_string(path) {
                    Ok(value) => value,
                    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                    Err(error) => {
                        return Err(ferryx_foundation::ipc_error::IpcError::internal(
                            error.to_string(),
                        ))
                    }
                };
                value.trim().parse::<u16>().map(Some).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })
            })
            .await;
            let port = match port {
                Ok(Some(port)) => port,
                Ok(None) => return true,
                Err(_) => return false,
            };
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)),
            )
            .await
        };
        matches!(connected, Ok(Err(error)) if matches!(error.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Present,
    Absent,
    /// The inspection failed; treated exactly like `Present`.
    Unknown,
}

type Slot = Arc<tokio::sync::Mutex<Option<(Liveness, Instant)>>>;

/// Per-pid liveness answers shared by every caller. One probe runs per pid at a time: concurrent
/// callers queue on the pid's slot and take the answer the first one stored.
#[derive(Default)]
struct LivenessCache {
    slots: parking_lot::Mutex<HashMap<u32, Slot>>,
}

impl LivenessCache {
    async fn liveness<F, Fut>(&self, pid: u32, now: Instant, probe: F) -> Liveness
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Liveness>,
    {
        let slot = self.slots.lock().entry(pid).or_default().clone();
        let mut cached = slot.lock().await;
        if let Some((liveness, at)) = *cached {
            if liveness == Liveness::Absent || now.saturating_duration_since(at) < PRESENT_TTL {
                return liveness;
            }
        }
        let liveness = probe().await;
        *cached = Some((liveness, now));
        liveness
    }
}

fn global_cache() -> &'static LivenessCache {
    static CACHE: OnceLock<LivenessCache> = OnceLock::new();
    CACHE.get_or_init(LivenessCache::default)
}

/// Unix: `kill(pid, 0)` answers without spawning anything. Only `ESRCH` proves absence.
#[cfg(unix)]
async fn probe_process(pid: u32) -> Liveness {
    signal_zero(pid)
}

#[cfg(unix)]
fn signal_zero(pid: u32) -> Liveness {
    // pid 0 and negative values address process groups, never one predecessor.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Liveness::Unknown;
    };
    if pid <= 0 {
        return Liveness::Unknown;
    }
    // SAFETY: signal 0 performs only the existence and permission checks; nothing is delivered.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Liveness::Present;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Liveness::Absent,
        Some(libc::EPERM) => Liveness::Present,
        _ => Liveness::Unknown,
    }
}

#[cfg(windows)]
async fn probe_process(pid: u32) -> Liveness {
    ferryx_foundation::blocking::run_blocking(move || Ok(tasklist_liveness(pid)))
        .await
        .unwrap_or(Liveness::Unknown)
}

#[cfg(not(any(unix, windows)))]
async fn probe_process(_pid: u32) -> Liveness {
    Liveness::Unknown
}

/// Only a complete, successful process listing proves absence. An inspection failure,
/// permission error or reused PID keeps the route; none licenses a competing controller.
#[cfg(windows)]
fn tasklist_liveness(pid: u32) -> Liveness {
    let Ok(output) = crate::util::no_window_command("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
    else {
        return Liveness::Unknown;
    };
    if !output.status.success() {
        return Liveness::Unknown;
    }
    let Ok(text) = std::str::from_utf8(&output.stdout) else {
        return Liveness::Unknown;
    };
    let mut count = 0;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Some(found) = line
            .split("\",\"")
            .nth(1)
            .and_then(|value| value.parse::<u32>().ok())
        else {
            return Liveness::Unknown;
        };
        if found == pid {
            return Liveness::Present;
        }
        count += 1;
    }
    if count > 0 {
        Liveness::Absent
    } else {
        Liveness::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn present_answer_is_reused_within_ttl_and_reprobed_after() {
        let cache = LivenessCache::default();
        let probes = &AtomicUsize::new(0);
        let base = Instant::now();
        let probe = move || async move {
            probes.fetch_add(1, Ordering::SeqCst);
            Liveness::Present
        };
        assert_eq!(cache.liveness(41, base, probe).await, Liveness::Present);
        assert_eq!(
            cache
                .liveness(41, base + Duration::from_secs(2), probe)
                .await,
            Liveness::Present
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            1,
            "a fresh present answer is reused"
        );
        assert_eq!(
            cache.liveness(41, base + PRESENT_TTL, probe).await,
            Liveness::Present
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "an expired present answer is re-probed"
        );
    }

    #[tokio::test]
    async fn absence_is_permanent_and_unknown_is_never_absence() {
        let cache = LivenessCache::default();
        let base = Instant::now();
        assert_eq!(
            cache
                .liveness(7, base, || async { Liveness::Unknown })
                .await,
            Liveness::Unknown
        );
        assert_eq!(
            cache
                .liveness(7, base + PRESENT_TTL, || async { Liveness::Absent })
                .await,
            Liveness::Absent
        );
        let probes = &AtomicUsize::new(0);
        let later = base + Duration::from_secs(3600);
        let probe = move || async move {
            probes.fetch_add(1, Ordering::SeqCst);
            Liveness::Present
        };
        assert_eq!(cache.liveness(7, later, probe).await, Liveness::Absent);
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "absence is never re-probed"
        );
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_probe() {
        let cache = LivenessCache::default();
        let probes = &AtomicUsize::new(0);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let now = Instant::now();
        let first = cache.liveness(9, now, move || async move {
            probes.fetch_add(1, Ordering::SeqCst);
            released.await.unwrap();
            Liveness::Present
        });
        let second = cache.liveness(9, now, move || async move {
            probes.fetch_add(1, Ordering::SeqCst);
            Liveness::Absent
        });
        // `join!` polls in order: the first caller holds the slot inside its probe, the second
        // queues on the slot, then the release lets the first finish.
        let (a, b, ()) = tokio::join!(first, second, async move {
            release.send(()).unwrap();
        });
        assert_eq!((a, b), (Liveness::Present, Liveness::Present));
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failing_listing_backs_off_and_warns_at_most_once_per_interval() {
        let mut health = ListingHealth::default();
        let base = Instant::now();
        assert!(health.due(base));
        assert_eq!(health.failed(base), Some(0), "the first failure is logged");
        assert!(
            !health.due(base),
            "a failed predecessor is not dialled again at once"
        );

        let second = base + LISTING_RETRY_FIRST;
        assert!(health.due(second));
        assert_eq!(
            health.failed(second),
            None,
            "a repeat inside the interval is counted, not logged"
        );
        assert!(
            !health.due(second + LISTING_RETRY_FIRST),
            "the pause doubles"
        );
        assert!(health.due(second + LISTING_RETRY_FIRST * 2));

        for _ in 0..20 {
            assert_eq!(health.failed(second), None);
        }
        assert!(!health.due(second + LISTING_RETRY_MAX - Duration::from_millis(1)));
        assert!(
            health.due(second + LISTING_RETRY_MAX),
            "the pause is capped"
        );

        let later = base + LISTING_WARN_INTERVAL;
        assert_eq!(
            health.failed(later),
            Some(21),
            "the next warning reports what was suppressed"
        );
        assert!(health.succeeded(), "a recovery after failures is reported");
        assert!(health.due(later));
        assert!(!health.succeeded());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_exited_predecessor_whose_socket_is_gone_is_confirmed_dead() {
        let dir = tempfile::tempdir().unwrap();
        // Above every platform's pid limit: `kill(pid, 0)` answers ESRCH.
        let gone = LegacyPeer::new(dir.path().join("legacy-99999999-1.sock"), Vec::new());
        assert!(
            gone.confirmed_dead().await,
            "a vanished socket of an absent process was not proof"
        );
        assert!(gone.is_dead());
        let alive = LegacyPeer::new(
            dir.path()
                .join(format!("legacy-{}-1.sock", std::process::id())),
            Vec::new(),
        );
        assert!(
            !alive.confirmed_dead().await,
            "a live process is never confirmed dead"
        );
        assert!(!alive.is_dead());
    }

    #[cfg(unix)]
    #[test]
    fn signal_zero_distinguishes_live_and_reaped_processes() {
        assert_eq!(signal_zero(std::process::id()), Liveness::Present);
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // A reaped pid may be reused by an unrelated process; it is never reported as unknown.
        assert_ne!(signal_zero(pid), Liveness::Unknown);
        assert_eq!(signal_zero(0), Liveness::Unknown);
        assert_eq!(signal_zero(u32::MAX), Liveness::Unknown);
    }
}
