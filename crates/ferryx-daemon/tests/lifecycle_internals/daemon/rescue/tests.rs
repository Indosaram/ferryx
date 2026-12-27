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
