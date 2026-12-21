//! Recovery for a daemon stuck mid-handover (> 20s).
//!
//! During handover, the daemon creates `handover.inprogress` using
//! `OpenOptions::new().create_new(true)`. If the handover finishes normally,
//! the marker is removed. If the process hangs past [`STUCK_HANDOVER_TIMEOUT`],
//! the first client to call [`try_rescue`] atomically removes the marker as a
//! single-winner claim (`ErrorKind::NotFound` -> [`RescueOutcome::AlreadyClaimed`]),
//! removes the stale daemon lock file, collects descendant PIDs with start-time
//! verification, re-verifies each descendant's start time immediately before
//! signaling to narrow PID-reuse TOCTOU, delivers `SIGCONT` followed by `SIGHUP`
//! in reverse topological order (leaves first), and invokes the respawn hook.
//!
//! On Windows this module compiles to a no-op stub.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long `handover.inprogress` may remain untouched before the daemon counts as stuck.
pub const STUCK_HANDOVER_TIMEOUT: Duration = Duration::from_secs(20);

/// Filename of the atomic handover-in-progress marker inside the runtime directory.
pub const HANDOVER_MARKER_NAME: &str = "handover.inprogress";

/// Returns the canonical marker path for `runtime_dir`.
pub fn handover_marker_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(HANDOVER_MARKER_NAME)
}

/// Verified identity of a process: its PID bound to its kernel start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
}

/// Signals delivered to descendants of a stuck daemon during rescue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueSignal {
    Cont,
    Hup,
}

/// Outcome of a rescue attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RescueOutcome {
    /// No marker exists, or its age has not reached the stuck timeout (or predates the socket).
    NotStuck,
    /// Another caller already claimed and removed the marker.
    AlreadyClaimed,
    /// This caller won the atomic claim and completed cleanup/signaling/respawn.
    Rescued {
        signaled: Vec<ProcessIdentity>,
        skipped_reused: Vec<u32>,
        lock_removed: bool,
        respawned: bool,
    },
}

/// Reads process start times and direct children. Production uses [`SystemProcessInspector`];
/// tests inject deterministic mocks.
pub trait ProcessInspector: Send + Sync {
    fn start_time(&self, pid: u32) -> Option<u64>;
    fn children_of(&self, parent_pid: u32) -> Vec<u32>;
}

/// Delivers signals to rescued descendant processes. Production uses [`SystemProcessSignaler`];
/// tests inject recording mocks so live user processes are never touched.
pub trait ProcessSignaler: Send + Sync {
    fn send_signal(&self, pid: u32, signal: RescueSignal) -> std::io::Result<()>;
}

/// Atomically creates `handover.inprogress` using `create_new(true)`.
pub fn create_handover_marker(marker_path: &Path) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write as _;

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(marker_path)?;
    let _ = writeln!(file, "{}", std::process::id());
    Ok(())
}

/// Removes `handover.inprogress`, ignoring `NotFound`.
pub fn remove_handover_marker(marker_path: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(marker_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Returns `true` when `marker_mtime` is at least `timeout` old at `now`.
/// Returns `false` if the clock moved backward.
pub fn is_marker_stuck(marker_mtime: SystemTime, now: SystemTime, timeout: Duration) -> bool {
    now.duration_since(marker_mtime)
        .is_ok_and(|age| age >= timeout)
}

/// Same as [`is_marker_stuck`], but also ignores stale markers older than `socket_bound_at`.
pub fn is_marker_stuck_for_socket(
    marker_mtime: SystemTime,
    socket_bound_at: SystemTime,
    now: SystemTime,
    timeout: Duration,
) -> bool {
    marker_mtime > socket_bound_at && is_marker_stuck(marker_mtime, now, timeout)
}

/// Collects descendants of `root_pid` in topological order (parents before children)
/// with start-time verification. Iterating `.iter().rev()` yields leaves first.
pub fn collect_descendants(
    root_pid: u32,
    inspector: &dyn ProcessInspector,
) -> Vec<ProcessIdentity> {
    let own_pid = std::process::id();
    if root_pid <= 1 {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    visited.insert(root_pid);
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_pid);
    let mut ordered = Vec::new();

    while let Some(parent) = queue.pop_front() {
        for child in inspector.children_of(parent) {
            if child <= 1 || child == own_pid || !visited.insert(child) {
                continue;
            }
            let Some(start_time) = inspector.start_time(child) else {
                continue;
            };
            ordered.push(ProcessIdentity {
                pid: child,
                start_time,
            });
            queue.push_back(child);
        }
    }
    ordered
}

/// Re-verifies each descendant's start time immediately before signaling, then sends
/// `SIGCONT` followed by `SIGHUP` in reverse topological order (leaves first).
pub fn signal_descendants_reverse(
    descendants: &[ProcessIdentity],
    inspector: &dyn ProcessInspector,
    signaler: &dyn ProcessSignaler,
) -> (Vec<ProcessIdentity>, Vec<u32>) {
    let own_pid = std::process::id();
    let mut signaled = Vec::new();
    let mut skipped_reused = Vec::new();

    for identity in descendants.iter().rev() {
        if identity.pid <= 1 || identity.pid == own_pid {
            continue;
        }
        match inspector.start_time(identity.pid) {
            Some(current_start) if current_start == identity.start_time => {
                let _ = signaler.send_signal(identity.pid, RescueSignal::Cont);
                let _ = signaler.send_signal(identity.pid, RescueSignal::Hup);
                signaled.push(*identity);
            }
            _ => {
                skipped_reused.push(identity.pid);
            }
        }
    }
    (signaled, skipped_reused)
}

/// Full injectable rescue entrypoint used in both production and unit/integration tests.
#[cfg(unix)]
pub fn try_rescue_with<F>(
    marker_path: &Path,
    lock_path: &Path,
    stuck_daemon_pid: Option<u32>,
    timeout: Duration,
    now: SystemTime,
    inspector: &dyn ProcessInspector,
    signaler: &dyn ProcessSignaler,
    respawn: F,
) -> RescueOutcome
where
    F: FnOnce() -> bool,
{
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    // Open without following symlinks and take an exclusive non-blocking flock on
    // the marker inode itself. Relying on `unlink()` alone is NOT single-winner on
    // macOS APFS, where concurrent `unlink(2)` calls can both return 0.
    let marker_file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(marker_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RescueOutcome::NotStuck;
        }
        Err(_) => return RescueOutcome::NotStuck,
    };

    // SAFETY: `marker_file` is a valid open file descriptor owned by this scope.
    if unsafe { libc::flock(marker_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return RescueOutcome::AlreadyClaimed;
    }

    let Ok(fd_meta) = marker_file.metadata() else {
        return RescueOutcome::NotStuck;
    };
    let Ok(path_meta) = std::fs::symlink_metadata(marker_path) else {
        return RescueOutcome::AlreadyClaimed;
    };
    if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
        return RescueOutcome::AlreadyClaimed;
    }

    let Ok(modified) = fd_meta.modified() else {
        return RescueOutcome::NotStuck;
    };
    if !is_marker_stuck(modified, now, timeout) {
        return RescueOutcome::NotStuck;
    }

    // Atomic single-winner claim: we hold the exclusive flock on the exact inode
    // currently linked at `marker_path`.
    match std::fs::remove_file(marker_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RescueOutcome::AlreadyClaimed;
        }
        Err(_) => return RescueOutcome::AlreadyClaimed,
    }

    let lock_removed = match std::fs::remove_file(lock_path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(path = %lock_path.display(), %error, "Failed to remove stale daemon lock during rescue");
            false
        }
    };

    let own_pid = std::process::id();
    let (signaled, skipped_reused) = match stuck_daemon_pid {
        Some(pid) if pid > 1 && pid != own_pid => {
            let descendants = collect_descendants(pid, inspector);
            tracing::info!(
                pid,
                count = descendants.len(),
                "Signaling descendants of stuck handover daemon"
            );
            signal_descendants_reverse(&descendants, inspector, signaler)
        }
        _ => (Vec::new(), Vec::new()),
    };

    let respawned = respawn();
    RescueOutcome::Rescued {
        signaled,
        skipped_reused,
        lock_removed,
        respawned,
    }
}

/// Non-Unix no-op stub.
#[cfg(not(unix))]
pub fn try_rescue_with<F>(
    _marker_path: &Path,
    _lock_path: &Path,
    _stuck_daemon_pid: Option<u32>,
    _timeout: Duration,
    _now: SystemTime,
    _inspector: &dyn ProcessInspector,
    _signaler: &dyn ProcessSignaler,
    _respawn: F,
) -> RescueOutcome
where
    F: FnOnce() -> bool,
{
    RescueOutcome::NotStuck
}

/// Attempts to rescue a stuck daemon in `runtime_dir` using system process inspection
/// and real Unix signals.
pub fn try_rescue<F>(
    runtime_dir: &Path,
    lock_path: &Path,
    stuck_daemon_pid: Option<u32>,
    respawn: F,
) -> RescueOutcome
where
    F: FnOnce() -> bool,
{
    #[cfg(unix)]
    {
        let marker = handover_marker_path(runtime_dir);
        try_rescue_with(
            &marker,
            lock_path,
            stuck_daemon_pid,
            STUCK_HANDOVER_TIMEOUT,
            SystemTime::now(),
            &SystemProcessInspector,
            &SystemProcessSignaler,
            respawn,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (runtime_dir, lock_path, stuck_daemon_pid, respawn);
        RescueOutcome::NotStuck
    }
}

#[cfg(unix)]
pub struct SystemProcessInspector;

#[cfg(unix)]
impl ProcessInspector for SystemProcessInspector {
    fn start_time(&self, pid: u32) -> Option<u64> {
        crate::daemon::supervisor_peer::proc_info(pid)
            .ok()
            .map(|info| info.start)
    }

    fn children_of(&self, parent_pid: u32) -> Vec<u32> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: null buffer asks only for the current pid count.
            let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
            let Ok(count) = usize::try_from(count) else {
                return Vec::new();
            };
            let mut pids: Vec<libc::c_int> = vec![0; count + 64];
            let Ok(bytes) = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::c_int>())
            else {
                return Vec::new();
            };
            // SAFETY: `pids` is a valid buffer of `bytes` bytes.
            let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
            pids.truncate(usize::try_from(filled).unwrap_or(0).min(pids.len()));
            pids.into_iter()
                .filter_map(|pid| u32::try_from(pid).ok())
                .filter(|&pid| pid > 1)
                .filter(|&pid| {
                    crate::daemon::supervisor_peer::proc_info(pid)
                        .is_ok_and(|info| info.ppid == parent_pid)
                })
                .collect()
        }
        #[cfg(target_os = "linux")]
        {
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return Vec::new();
            };
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
                .filter(|&pid| pid > 1)
                .filter(|&pid| {
                    crate::daemon::supervisor_peer::proc_info(pid)
                        .is_ok_and(|info| info.ppid == parent_pid)
                })
                .collect()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = parent_pid;
            Vec::new()
        }
    }
}

#[cfg(unix)]
pub struct SystemProcessSignaler;

#[cfg(unix)]
impl ProcessSignaler for SystemProcessSignaler {
    fn send_signal(&self, pid: u32, signal: RescueSignal) -> std::io::Result<()> {
        if pid <= 1 || pid == std::process::id() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let pid = libc::pid_t::try_from(pid)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let sig = match signal {
            RescueSignal::Cont => libc::SIGCONT,
            RescueSignal::Hup => libc::SIGHUP,
        };
        // SAFETY: delivers a standard signal to one verified positive pid.
        if unsafe { libc::kill(pid, sig) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    struct MockInspector {
        children: HashMap<u32, Vec<u32>>,
        start_times: Mutex<HashMap<u32, u64>>,
        /// Optional hook to simulate PID reuse after initial collection.
        reuse_after_reads: Option<(u32, u64, AtomicUsize, usize)>,
    }

    impl MockInspector {
        fn new(children: HashMap<u32, Vec<u32>>, start_times: HashMap<u32, u64>) -> Self {
            Self {
                children,
                start_times: Mutex::new(start_times),
                reuse_after_reads: None,
            }
        }

        fn with_pid_reuse(mut self, pid: u32, new_start_time: u64, after_reads: usize) -> Self {
            self.reuse_after_reads = Some((pid, new_start_time, AtomicUsize::new(0), after_reads));
            self
        }
    }

    impl ProcessInspector for MockInspector {
        fn start_time(&self, pid: u32) -> Option<u64> {
            if let Some((target_pid, new_start, counter, after_reads)) = &self.reuse_after_reads {
                if pid == *target_pid {
                    let count = counter.fetch_add(1, Ordering::SeqCst);
                    if count >= *after_reads {
                        return Some(*new_start);
                    }
                }
            }
            self.start_times.lock().get(&pid).copied()
        }

        fn children_of(&self, parent_pid: u32) -> Vec<u32> {
            self.children.get(&parent_pid).cloned().unwrap_or_default()
        }
    }

    #[derive(Default)]
    struct RecordingSignaler {
        events: Mutex<Vec<(u32, RescueSignal)>>,
    }

    impl ProcessSignaler for RecordingSignaler {
        fn send_signal(&self, pid: u32, signal: RescueSignal) -> std::io::Result<()> {
            self.events.lock().push((pid, signal));
            Ok(())
        }
    }

    #[test]
    fn marker_timeout_and_socket_age_checks() {
        let bound = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let handed = bound + Duration::from_secs(60);

        assert!(!is_marker_stuck(
            handed,
            handed + Duration::from_secs(19),
            STUCK_HANDOVER_TIMEOUT
        ));
        assert!(is_marker_stuck(
            handed,
            handed + STUCK_HANDOVER_TIMEOUT,
            STUCK_HANDOVER_TIMEOUT
        ));
        // Clock went backward.
        assert!(!is_marker_stuck(handed, bound, STUCK_HANDOVER_TIMEOUT));
        // Stale marker older than freshly bound socket must not trigger rescue.
        let rebound = handed + Duration::from_secs(5);
        assert!(!is_marker_stuck_for_socket(
            handed,
            rebound,
            handed + Duration::from_secs(60),
            STUCK_HANDOVER_TIMEOUT
        ));
    }

    #[test]
    fn create_handover_marker_is_exclusive_create_new() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = handover_marker_path(dir.path());
        create_handover_marker(&marker).expect("first create succeeds");
        let err = create_handover_marker(&marker).expect_err("second create must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn rescue_skips_marker_younger_than_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = handover_marker_path(dir.path());
        let lock = dir.path().join("daemon.lock");
        create_handover_marker(&marker).expect("create marker");
        std::fs::write(&lock, b"locked").expect("create lock");

        let mtime = std::fs::symlink_metadata(&marker)
            .expect("meta")
            .modified()
            .expect("mtime");
        let inspector = MockInspector::new(HashMap::new(), HashMap::new());
        let signaler = RecordingSignaler::default();
        let respawn_called = AtomicUsize::new(0);

        let outcome = try_rescue_with(
            &marker,
            &lock,
            Some(4242),
            STUCK_HANDOVER_TIMEOUT,
            mtime + Duration::from_secs(19),
            &inspector,
            &signaler,
            || {
                respawn_called.fetch_add(1, Ordering::SeqCst);
                true
            },
        );

        assert_eq!(outcome, RescueOutcome::NotStuck);
        assert!(marker.exists(), "marker must stay when not stuck");
        assert!(lock.exists(), "lock must stay when not stuck");
        assert_eq!(respawn_called.load(Ordering::SeqCst), 0);
        assert!(signaler.events.lock().is_empty());
    }

    #[test]
    fn rescue_claims_stale_marker_signals_reverse_order_and_respawns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = handover_marker_path(dir.path());
        let lock = dir.path().join("daemon.lock");
        create_handover_marker(&marker).expect("create marker");
        std::fs::write(&lock, b"locked").expect("create lock");

        let mtime = std::fs::symlink_metadata(&marker)
            .expect("meta")
            .modified()
            .expect("mtime");

        // Tree: daemon (1000) -> shell (2000) -> leaf (3000)
        let mut children = HashMap::new();
        children.insert(1000, vec![2000]);
        children.insert(2000, vec![3000]);
        let mut starts = HashMap::new();
        starts.insert(2000, 222);
        starts.insert(3000, 333);

        let inspector = MockInspector::new(children, starts);
        let signaler = RecordingSignaler::default();

        let outcome = try_rescue_with(
            &marker,
            &lock,
            Some(1000),
            STUCK_HANDOVER_TIMEOUT,
            mtime + Duration::from_secs(21),
            &inspector,
            &signaler,
            || true,
        );

        assert_eq!(
            outcome,
            RescueOutcome::Rescued {
                signaled: vec![
                    ProcessIdentity {
                        pid: 3000,
                        start_time: 333
                    },
                    ProcessIdentity {
                        pid: 2000,
                        start_time: 222
                    },
                ],
                skipped_reused: vec![],
                lock_removed: true,
                respawned: true,
            }
        );
        assert!(!marker.exists(), "marker must be removed by winner");
        assert!(!lock.exists(), "stale lock must be removed");
        assert_eq!(
            *signaler.events.lock(),
            vec![
                (3000, RescueSignal::Cont),
                (3000, RescueSignal::Hup),
                (2000, RescueSignal::Cont),
                (2000, RescueSignal::Hup),
            ]
        );
    }

    #[test]
    fn rescue_skips_reused_pid_when_start_time_changes_before_signal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = handover_marker_path(dir.path());
        let lock = dir.path().join("daemon.lock");
        create_handover_marker(&marker).expect("create marker");
        std::fs::write(&lock, b"locked").expect("create lock");

        let mtime = std::fs::symlink_metadata(&marker)
            .expect("meta")
            .modified()
            .expect("mtime");

        let mut children = HashMap::new();
        children.insert(1000, vec![2000, 2001]);
        let mut starts = HashMap::new();
        starts.insert(2000, 200);
        starts.insert(2001, 201);

        // Simulate PID 2001 being reused (start_time changes from 201 to 9999) on re-verification.
        let inspector = MockInspector::new(children, starts).with_pid_reuse(2001, 9999, 1);
        let signaler = RecordingSignaler::default();

        let outcome = try_rescue_with(
            &marker,
            &lock,
            Some(1000),
            STUCK_HANDOVER_TIMEOUT,
            mtime + Duration::from_secs(21),
            &inspector,
            &signaler,
            || true,
        );

        assert_eq!(
            outcome,
            RescueOutcome::Rescued {
                signaled: vec![ProcessIdentity {
                    pid: 2000,
                    start_time: 200
                }],
                skipped_reused: vec![2001],
                lock_removed: true,
                respawned: true,
            }
        );
        assert_eq!(
            *signaler.events.lock(),
            vec![(2000, RescueSignal::Cont), (2000, RescueSignal::Hup)]
        );
    }

    #[test]
    fn concurrent_rescue_callers_have_strictly_one_winner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = handover_marker_path(dir.path());
        let lock = dir.path().join("daemon.lock");
        create_handover_marker(&marker).expect("create marker");
        std::fs::write(&lock, b"locked").expect("create lock");

        let mtime = std::fs::symlink_metadata(&marker)
            .expect("meta")
            .modified()
            .expect("mtime");
        let now = mtime + Duration::from_secs(25);

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let marker = marker.clone();
            let lock = lock.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let inspector = MockInspector::new(HashMap::new(), HashMap::new());
                let signaler = RecordingSignaler::default();
                barrier.wait();
                try_rescue_with(
                    &marker,
                    &lock,
                    None,
                    STUCK_HANDOVER_TIMEOUT,
                    now,
                    &inspector,
                    &signaler,
                    || true,
                )
            }));
        }

        let results: Vec<RescueOutcome> = handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect();

        let rescued_count = results
            .iter()
            .filter(|r| matches!(r, RescueOutcome::Rescued { .. }))
            .count();
        let claimed_count = results
            .iter()
            .filter(|r| matches!(r, RescueOutcome::AlreadyClaimed | RescueOutcome::NotStuck))
            .count();
        assert_eq!(
            rescued_count, 1,
            "exactly one caller must win rescue: {results:?}"
        );
        assert_eq!(
            claimed_count, 1,
            "the second caller must lose claim: {results:?}"
        );
    }
}
