use super::collector::exercise_evidence_collector_seam;
use super::*;
use std::sync::Mutex;

struct MockClock {
    now: Arc<Mutex<(Instant, SystemTime)>>,
}

impl MockClock {
    fn new() -> Self {
        Self {
            now: Arc::new(Mutex::new((Instant::now(), SystemTime::now()))),
        }
    }

    fn advance(&self, duration: Duration) {
        let mut guard = self.now.lock().unwrap();
        guard.0 += duration;
        guard.1 += duration;
    }
}

impl WatchdogClock for MockClock {
    fn now_monotonic(&self) -> Instant {
        self.now.lock().unwrap().0
    }

    fn now_system(&self) -> SystemTime {
        self.now.lock().unwrap().1
    }
}

type DispatchCallbacks = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

struct MockDispatcher {
    callbacks: DispatchCallbacks,
    total_dispatched: Arc<AtomicU64>,
}

impl MockDispatcher {
    fn new() -> Self {
        Self {
            callbacks: Arc::new(Mutex::new(Vec::new())),
            total_dispatched: Arc::new(AtomicU64::new(0)),
        }
    }

    fn drain(&self) {
        let mut list = self.callbacks.lock().unwrap();
        for cb in list.drain(..) {
            cb();
        }
    }

    fn pending_count(&self) -> usize {
        self.callbacks.lock().unwrap().len()
    }

    fn total_count(&self) -> u64 {
        self.total_dispatched.load(Ordering::SeqCst)
    }
}

impl MainThreadDispatcher for MockDispatcher {
    fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String> {
        self.total_dispatched.fetch_add(1, Ordering::SeqCst);
        self.callbacks.lock().unwrap().push(task);
        Ok(())
    }
}

struct MockSink {
    hangs: Arc<Mutex<Vec<(u64, u64)>>>,
    recoveries: Arc<Mutex<Vec<(f64, u64)>>>,
}

impl MockSink {
    fn new() -> Self {
        Self {
            hangs: Arc::new(Mutex::new(Vec::new())),
            recoveries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn hang_count(&self) -> usize {
        self.hangs.lock().unwrap().len()
    }

    fn recovery_count(&self) -> usize {
        self.recoveries.lock().unwrap().len()
    }
}

impl EvidenceSink for MockSink {
    fn record_hang(&self, hang_duration_ms: u64, threshold_ms: u64, _custom_dir: Option<&Path>) {
        self.hangs
            .lock()
            .unwrap()
            .push((hang_duration_ms, threshold_ms));
    }

    fn record_recovery(&self, wall_time_ms: f64, hang_duration_ms: u64) {
        self.recoveries
            .lock()
            .unwrap()
            .push((wall_time_ms, hang_duration_ms));
    }
}

#[test]
fn test_healthy_loop_acknowledges_heartbeats() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let mut engine = WatchdogEngine::new(WatchdogConfig::default());

    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert!(!engine.is_pending());

    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert!(engine.is_pending());

    dispatcher.drain();
    assert_eq!(dispatcher.pending_count(), 0);

    clock.advance(Duration::from_secs(1));
    engine.tick(&clock, &dispatcher, &sink);

    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert_eq!(dispatcher.total_count(), 2);
    assert_eq!(sink.hang_count(), 0);
}

#[test]
fn test_at_most_one_pending_heartbeat_enforced_when_hung() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let config = WatchdogConfig {
        hang_threshold: Duration::from_secs(5),
        cooldown_interval: Duration::from_secs(60),
        ..WatchdogConfig::default()
    };
    let mut engine = WatchdogEngine::new(config);

    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);

    for i in 1..=4 {
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        if i >= 1 {
            assert_eq!(engine.current_state(), WatchdogState::Slow);
        }
        assert_eq!(sink.hang_count(), 0);
    }

    clock.advance(Duration::from_secs(1));
    engine.tick(&clock, &dispatcher, &sink);

    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert_eq!(engine.current_state(), WatchdogState::Hung);
    assert_eq!(sink.hang_count(), 1);
    let (hang_dur, thresh) = sink.hangs.lock().unwrap()[0];
    assert_eq!(thresh, 5000);
    assert!(hang_dur >= 5000);
}

#[test]
fn test_repeated_sleep_gaps_preserves_pending_seq_and_keeps_queue_length_one() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let config = WatchdogConfig {
        heartbeat_interval: Duration::from_secs(1),
        sleep_gap_tolerance: Duration::from_secs(3),
        hang_threshold: Duration::from_secs(5),
        ..WatchdogConfig::default()
    };
    let mut engine = WatchdogEngine::new(config);

    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);

    clock.advance(Duration::from_secs(20));
    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert_eq!(sink.hang_count(), 0);
    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert!(engine.is_pending());

    clock.advance(Duration::from_secs(45));
    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert_eq!(sink.hang_count(), 0);
    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert!(engine.is_pending());

    clock.advance(Duration::from_secs(15));
    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert_eq!(sink.hang_count(), 0);
    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert!(engine.is_pending());

    for _ in 0..5 {
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
    }
    assert_eq!(dispatcher.total_count(), 1);
    assert_eq!(dispatcher.pending_count(), 1);
    assert_eq!(engine.current_state(), WatchdogState::Hung);
    assert_eq!(sink.hang_count(), 1);
}

#[test]
fn test_cooldown_prevents_repeated_capture_during_continuous_hang() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let config = WatchdogConfig {
        hang_threshold: Duration::from_secs(5),
        cooldown_interval: Duration::from_secs(60),
        ..WatchdogConfig::default()
    };
    let mut engine = WatchdogEngine::new(config);

    engine.tick(&clock, &dispatcher, &sink);

    for _ in 0..5 {
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
    }
    assert_eq!(sink.hang_count(), 1);

    for _ in 0..59 {
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(sink.hang_count(), 1);
        assert_eq!(dispatcher.total_count(), 1);
    }

    clock.advance(Duration::from_secs(1));
    engine.tick(&clock, &dispatcher, &sink);
    assert_eq!(sink.hang_count(), 2);
    assert_eq!(dispatcher.total_count(), 1);
}

#[test]
fn test_recovery_after_hang() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let config = WatchdogConfig {
        hang_threshold: Duration::from_secs(5),
        ..WatchdogConfig::default()
    };
    let mut engine = WatchdogEngine::new(config);

    engine.tick(&clock, &dispatcher, &sink);
    for _ in 0..5 {
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
    }
    assert_eq!(engine.current_state(), WatchdogState::Hung);

    dispatcher.drain();
    clock.advance(Duration::from_secs(1));
    engine.tick(&clock, &dispatcher, &sink);

    assert_eq!(engine.current_state(), WatchdogState::Healthy);
    assert_eq!(sink.recovery_count(), 1);
    let (_, rec_dur) = sink.recoveries.lock().unwrap()[0];
    assert!(rec_dur >= 5000);
}

#[test]
fn test_condvar_interruptible_shutdown() {
    let shutdown = Arc::new(WatchdogShutdown {
        stopped: Mutex::new(false),
        condvar: Condvar::new(),
        presence: Mutex::new(WindowPresence::at_start(Instant::now())),
    });
    let handle = WatchdogHandle {
        shutdown: Arc::clone(&shutdown),
    };

    let thread_shutdown = Arc::clone(&shutdown);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    let thread = std::thread::spawn(move || {
        let guard = thread_shutdown.stopped.lock().unwrap();
        ready_tx.send(()).unwrap();
        let (guard, _) = thread_shutdown
            .condvar
            .wait_timeout(guard, Duration::from_secs(60))
            .unwrap();
        let was_stopped = *guard;
        let _ = done_tx.send(was_stopped);
    });

    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!handle.is_stopped());
    handle.stop();
    assert!(handle.is_stopped());

    let received = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("thread woke up immediately via condvar interrupt");
    assert!(received);
    thread.join().expect("thread joined cleanly");
}

#[test]
fn test_evidence_collector_isolated_seam() {
    let temp_dir = tempfile::tempdir().expect("created temp dir");
    let current_pid = std::process::id();

    let res = exercise_evidence_collector_seam(current_pid, temp_dir.path(), 6200);
    assert!(
        res.is_ok(),
        "Collector seam must succeed without hanging: {res:?}"
    );
    let evidence = res.unwrap();

    assert_eq!(evidence.pid, current_pid);
    assert_eq!(evidence.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(evidence.snapshot_tag, env!("CARGO_PKG_VERSION"));
    assert_eq!(evidence.hang_duration_ms, 6200);
    assert_eq!(evidence.threshold_ms, 5000);

    let meta_path = evidence.metadata_path.expect("metadata path present");
    assert!(Path::new(&meta_path).exists(), "Metadata file must exist");

    let meta_raw = std::fs::read_to_string(&meta_path).expect("read metadata json");
    let parsed: serde_json::Value = serde_json::from_str(&meta_raw).expect("parsed metadata json");

    assert_eq!(parsed["pid"].as_u64().unwrap(), current_pid as u64);
    assert_eq!(parsed["hangDurationMs"].as_u64().unwrap(), 6200);
    assert_eq!(
        parsed["snapshotTag"].as_str().unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        parsed["metadataPath"]
            .as_str()
            .expect("metadataPath not null in on-disk json"),
        meta_path
    );

    let sample_path = evidence.sample_output_path.expect("sample path present");
    assert!(Path::new(&sample_path).exists(), "Sample file must exist");
}

#[test]
fn test_evidence_collector_fails_truthfully_on_invalid_dir() {
    let temp_file = tempfile::NamedTempFile::new().expect("created temp file");
    let invalid_dir = temp_file.path().join("impossible_sub");
    let current_pid = std::process::id();

    let res = exercise_evidence_collector_seam(current_pid, &invalid_dir, 6200);
    assert!(
        res.is_err(),
        "Collector seam must return Err when writing fails"
    );
}

#[test]
fn test_single_capture_in_flight_guard() {
    let sink = ProductionEvidenceSink::new(
        std::process::id(),
        env!("CARGO_PKG_VERSION").to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
    );

    assert!(!sink.capture_in_flight.load(Ordering::SeqCst));

    sink.capture_in_flight.store(true, Ordering::SeqCst);
    sink.record_hang(6000, 5000, None);

    assert!(sink.capture_in_flight.load(Ordering::SeqCst));
    sink.capture_in_flight.store(false, Ordering::SeqCst);
    assert!(!sink.capture_in_flight.load(Ordering::SeqCst));
}

fn presence(visible: bool, focused: bool, last_active: Option<Instant>) -> WindowPresence {
    WindowPresence {
        visible,
        focused,
        last_active,
    }
}

#[test]
fn test_heartbeat_cadence_follows_window_presence() {
    let config = WatchdogConfig::default();
    let now = Instant::now();
    let active = Some(config.heartbeat_interval);
    let idle = Some(config.idle_heartbeat_interval);

    assert_eq!(
        heartbeat_cadence(&config, &presence(true, true, None), now),
        active
    );
    let recent = now - Duration::from_secs(30);
    assert_eq!(
        heartbeat_cadence(&config, &presence(true, false, Some(recent)), now),
        active
    );
    let stale = now - Duration::from_secs(61);
    assert_eq!(
        heartbeat_cadence(&config, &presence(true, false, Some(stale)), now),
        idle
    );
    assert_eq!(
        heartbeat_cadence(&config, &presence(true, false, None), now),
        idle
    );
    assert_eq!(
        heartbeat_cadence(&config, &presence(false, true, Some(now)), now),
        None
    );
    assert_eq!(config.heartbeat_interval, Duration::from_secs(1));
    assert_eq!(config.idle_heartbeat_interval, Duration::from_secs(15));
    assert_eq!(config.hang_threshold, Duration::from_secs(5));
}

#[test]
fn test_next_heartbeat_wait_parks_waits_and_ticks() {
    let config = WatchdogConfig::default();
    let now = Instant::now();
    let focused = presence(true, true, Some(now));
    let last_tick = now - Duration::from_millis(400);

    assert_eq!(
        next_heartbeat_wait(&config, &presence(false, false, None), last_tick, now),
        HeartbeatWait::Park
    );
    assert_eq!(
        next_heartbeat_wait(&config, &focused, last_tick, now),
        HeartbeatWait::For(Duration::from_millis(600))
    );
    assert_eq!(
        next_heartbeat_wait(&config, &focused, now - Duration::from_secs(1), now),
        HeartbeatWait::Tick(Duration::from_secs(1))
    );
    let idle = presence(true, false, None);
    assert_eq!(
        next_heartbeat_wait(&config, &idle, now - Duration::from_secs(1), now),
        HeartbeatWait::For(Duration::from_secs(14))
    );
    assert_eq!(
        next_heartbeat_wait(&config, &idle, now - Duration::from_secs(15), now),
        HeartbeatWait::Tick(Duration::from_secs(15))
    );
}

#[test]
fn test_idle_cadence_still_reports_a_hang_instead_of_a_sleep_gap() {
    let clock = MockClock::new();
    let dispatcher = MockDispatcher::new();
    let sink = MockSink::new();
    let config = WatchdogConfig::default();
    let idle = config.idle_heartbeat_interval;
    let mut engine = WatchdogEngine::new(config);

    engine.tick_with_interval(idle, &clock, &dispatcher, &sink);
    assert_eq!(dispatcher.total_count(), 1);

    // The main thread never answered across one idle period.
    clock.advance(idle);
    engine.tick_with_interval(idle, &clock, &dispatcher, &sink);
    assert_eq!(engine.current_state(), WatchdogState::Hung);
    assert_eq!(sink.hang_count(), 1);
    assert_eq!(dispatcher.total_count(), 1);
}

#[test]
fn test_focus_loss_keeps_the_window_recently_active() {
    let shared = WatchdogShutdown {
        stopped: Mutex::new(false),
        condvar: Condvar::new(),
        presence: Mutex::new(presence(true, true, None)),
    };
    let lost_at = Instant::now();
    shared.update_presence(true, false, lost_at);
    let observed = *shared.presence.lock().unwrap();
    assert_eq!(observed, presence(true, false, Some(lost_at)));
    let config = WatchdogConfig::default();
    assert_eq!(
        heartbeat_cadence(&config, &observed, lost_at + Duration::from_secs(59)),
        Some(config.heartbeat_interval)
    );
    assert_eq!(
        heartbeat_cadence(&config, &observed, lost_at + Duration::from_secs(60)),
        Some(config.idle_heartbeat_interval)
    );
}

struct SignalingDispatcher(Mutex<std::sync::mpsc::Sender<()>>);

impl MainThreadDispatcher for SignalingDispatcher {
    fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String> {
        task();
        let _ = self.0.lock().unwrap().send(());
        Ok(())
    }
}

#[test]
fn test_parked_loop_resumes_heartbeats_when_a_window_shows() {
    let shared = Arc::new(WatchdogShutdown {
        stopped: Mutex::new(false),
        condvar: Condvar::new(),
        presence: Mutex::new(presence(false, false, None)),
    });
    let handle = WatchdogHandle {
        shutdown: Arc::clone(&shared),
    };
    let (dispatched_tx, dispatched_rx) = std::sync::mpsc::channel();
    let thread_shared = Arc::clone(&shared);
    let thread = std::thread::spawn(move || {
        // The first tick still waits one cadence after the loop starts. At the default 1 s that
        // wait plus thread scheduling under a loaded full-suite run outlasted the old 10 s bound,
        // so the cadence is 1 ms here: what remains to wait for is the wake itself.
        let mut engine = WatchdogEngine::new(WatchdogConfig {
            heartbeat_interval: Duration::from_millis(1),
            ..WatchdogConfig::default()
        });
        let dispatcher = SignalingDispatcher(Mutex::new(dispatched_tx));
        run_heartbeat_loop(
            &thread_shared,
            &mut engine,
            &ProductionClock,
            &dispatcher,
            &MockSink::new(),
        );
    });

    // Hidden at start: the loop parks with no deadline, so only this wakes it. The bound only
    // caps a broken wake; a working one answers within the 1 ms cadence plus scheduling.
    shared.update_presence(true, true, Instant::now());
    dispatched_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("a shown, focused window resumes heartbeats");

    handle.stop();
    thread.join().expect("loop exits on stop");
}
