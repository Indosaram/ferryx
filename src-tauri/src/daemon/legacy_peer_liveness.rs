//! A failed connection alone does not surrender predecessor ownership.
use super::LegacyPeer;
use std::collections::HashMap;
use std::future::Future;
use std::io::ErrorKind;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How long a "still there" (or "could not tell") answer for a predecessor pid is reused.
/// Absence is final and kept for the life of the process.
const PRESENT_TTL: Duration = Duration::from_secs(3);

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

    pub(crate) async fn confirmed_dead(&self) -> bool {
        let Some(pid) = self.pid() else {
            return false;
        };
        let liveness = global_cache()
            .liveness(pid, Instant::now(), || probe_process(pid))
            .await;
        if liveness != Liveness::Absent {
            return false;
        }
        let path = self.socket_path().to_path_buf();
        let validated = crate::ipc::run_blocking(move || {
            crate::daemon::server::validate_runtime_socket_path(&path)
                .map_err(crate::ipc::IpcError::internal)
        })
        .await;
        if validated.is_err() {
            return false;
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
            let port = crate::ipc::run_blocking(move || {
                let value = match std::fs::read_to_string(path) {
                    Ok(value) => value,
                    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(crate::ipc::IpcError::internal(error.to_string())),
                };
                value
                    .trim()
                    .parse::<u16>()
                    .map(Some)
                    .map_err(|error| crate::ipc::IpcError::internal(error.to_string()))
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
    crate::ipc::run_blocking(move || Ok(tasklist_liveness(pid)))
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
