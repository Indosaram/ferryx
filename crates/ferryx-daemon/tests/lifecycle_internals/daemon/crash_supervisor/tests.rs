use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// No polling: the log is closed before `run_supervision` returns, and a fixed sleep would let a
/// test pass on timing luck instead of on the recorded decision.
fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).expect("the supervision run writes its restart log")
}

/// A host whose daemons exit with a scripted status, so the loop runs against real process
/// exits without waiting on anything. `unattended` counts the refusal path's one start
/// separately from the loop's, which is what makes "one start, zero restarts" assertable.
struct ScriptedHost {
    exits: Vec<ExitObservation>,
    deliberate: DeliberateExit,
    spawns: Arc<AtomicUsize>,
    unattended: Arc<AtomicUsize>,
    claim: Result<(), SupervisorClaimError>,
    waited: usize,
    banners: Vec<String>,
}

impl ScriptedHost {
    fn new(exits: Vec<ExitObservation>, deliberate: DeliberateExit) -> Self {
        Self {
            exits,
            deliberate,
            spawns: Arc::new(AtomicUsize::new(0)),
            unattended: Arc::new(AtomicUsize::new(0)),
            claim: Ok(()),
            waited: 0,
            banners: Vec::new(),
        }
    }

    /// A host whose runtime another supervisor already owns.
    fn already_supervised(exits: Vec<ExitObservation>) -> Self {
        Self {
            claim: Err(SupervisorClaimError::AlreadyRunning {
                path: PathBuf::from("/tmp/fx/daemon-supervisor.lock"),
            }),
            ..Self::new(exits, DeliberateExit::None)
        }
    }
}

impl SupervisedHost for ScriptedHost {
    fn exclusive_ownership(&mut self) -> Result<(), SupervisorClaimError> {
        self.claim.clone()
    }

    fn spawn_daemon(&mut self) -> Result<u32, String> {
        let spawn = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(spawn as u32)
    }

    fn spawn_unattended(&mut self) -> Result<u32, String> {
        let spans = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        self.unattended.fetch_add(1, Ordering::SeqCst);
        Ok(spans as u32)
    }

    fn wait(&mut self, _pid: u32) -> Result<ExitObservation, String> {
        let observed = self
            .exits
            .get(self.waited)
            .copied()
            .unwrap_or(ExitObservation::code(1));
        self.waited += 1;
        Ok(observed)
    }

    fn deliberate_exit(&mut self, _pid: u32) -> DeliberateExit {
        self.deliberate
    }

    fn sleep(&mut self, _duration: Duration) {}

    fn banner(&mut self, message: &str) {
        self.banners.push(message.to_string());
    }
}

struct LiveKeeper;
impl KeeperPresence for LiveKeeper {
    fn live_keeper(&self) -> KeeperStatus {
        KeeperStatus::Live { pid: Some(4242) }
    }

    fn owns_new_sessions(&self) -> bool {
        true
    }
}

/// Live once, then absent: a keeper that exits while the daemon is still running.
struct KeeperDiesAfterOneCheck(AtomicUsize);

impl KeeperPresence for KeeperDiesAfterOneCheck {
    fn live_keeper(&self) -> KeeperStatus {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            KeeperStatus::Live { pid: Some(4242) }
        } else {
            KeeperStatus::Absent {
                detail: "keeper exited while the daemon ran".to_string(),
            }
        }
    }

    fn owns_new_sessions(&self) -> bool {
        true
    }
}

/// The plan's hazard state: a keeper answers, but every session is still direct-owned.
struct LiveKeeperWithoutOwnership;

impl KeeperPresence for LiveKeeperWithoutOwnership {
    fn live_keeper(&self) -> KeeperStatus {
        KeeperStatus::Live { pid: Some(4242) }
    }
}

/// Live and owning at startup, then still live but no longer owning.
struct KeeperLosesOwnershipAfterOneCheck(AtomicUsize);

impl KeeperPresence for KeeperLosesOwnershipAfterOneCheck {
    fn live_keeper(&self) -> KeeperStatus {
        KeeperStatus::Live { pid: Some(4242) }
    }

    fn owns_new_sessions(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst) == 0
    }
}

fn policy() -> RestartPolicy {
    RestartPolicy {
        max_restarts: MAX_RESTARTS_PER_WINDOW,
        window: RESTART_WINDOW,
        base_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
    }
}

fn run(dir: &Path, host: &mut ScriptedHost, keeper: &dyn KeeperPresence) -> (StopReason, String) {
    run_waiting(dir, host, keeper, Duration::ZERO)
}

fn run_waiting(
    dir: &Path,
    host: &mut ScriptedHost,
    keeper: &dyn KeeperPresence,
    startup_keeper_wait: Duration,
) -> (StopReason, String) {
    let log = RestartLog::at(dir.join(RESTART_LOG_NAME));
    let supervision = Supervision {
        log: &log,
        policy: policy(),
        keeper,
        startup_keeper_wait,
    };
    let result = run_supervision(host, &supervision);
    let text = read_log(log.path());
    (result, text)
}

/// Absent for the first `.1` probes, then live and owning: a keeper launchd started after the
/// supervisor at login.
struct KeeperUpAfterProbes(AtomicUsize, usize);

impl KeeperPresence for KeeperUpAfterProbes {
    fn live_keeper(&self) -> KeeperStatus {
        if self.0.fetch_add(1, Ordering::SeqCst) < self.1 {
            KeeperStatus::Absent {
                detail: "no keeper socket yet".to_string(),
            }
        } else {
            KeeperStatus::Live { pid: Some(4242) }
        }
    }

    fn owns_new_sessions(&self) -> bool {
        true
    }
}

/// The 2026-12-14 login race: the keeper came up after the supervisor's first probe. Waiting
/// must turn that into a supervised start with no refusal and no banner.
#[test]
fn a_keeper_that_comes_up_during_the_startup_wait_is_supervised() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(vec![ExitObservation::code(0)], DeliberateExit::CleanExit);
    let keeper = KeeperUpAfterProbes(AtomicUsize::new(0), 16);
    let (result, log) = run_waiting(dir.path(), &mut host, &keeper, KEEPER_STARTUP_WAIT);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("supervised_restart=off"), "{log}");
    assert!(!log.contains("event=banner"), "{log}");
    assert_eq!(host.unattended.load(Ordering::SeqCst), 0, "{log}");
    assert_eq!(host.spawns.load(Ordering::SeqCst), 1, "{log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
}

/// Single-daemon mode starts immediately without waiting on or refusing for a retired keeper.
#[test]
fn single_daemon_supervision_starts_without_waiting_for_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(9), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let keeper = KeeperUpAfterProbes(AtomicUsize::new(0), usize::MAX);
    let (result, log) = run_waiting(dir.path(), &mut host, &keeper, KEEPER_STARTUP_POLL * 4);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(
        keeper.0.load(Ordering::SeqCst),
        0,
        "retired keeper is not probed"
    );
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("event=banner"), "{log}");
    assert_eq!(host.unattended.load(Ordering::SeqCst), 0, "{log}");
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
}

/// A lingering legacy keeper that does not own new sessions never blocks supervision or emits a banner.
#[test]
fn a_live_keeper_without_ownership_still_supervises_single_daemon() {
    struct CountingWithoutOwnership(AtomicUsize);
    impl KeeperPresence for CountingWithoutOwnership {
        fn live_keeper(&self) -> KeeperStatus {
            self.0.fetch_add(1, Ordering::SeqCst);
            KeeperStatus::Live { pid: Some(4242) }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(9), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let keeper = CountingWithoutOwnership(AtomicUsize::new(0));
    let (result, log) = run_waiting(dir.path(), &mut host, &keeper, KEEPER_STARTUP_WAIT);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(keeper.0.load(Ordering::SeqCst), 0, "{log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
}

#[test]
fn abnormal_exit_restarts_once_and_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    // One crash, then a daemon that stays down (waited again with no exit scripted) until the
    // harness stops reading: the second wait returns code 0, which ends supervision.
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(11), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let (result, log) = run(dir.path(), &mut host, &LiveKeeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "an abnormal exit must be restarted exactly once, then the exit 0 stops the loop: {log}"
    );
    assert_eq!(
        host.spawns.load(Ordering::SeqCst),
        2,
        "one initial start plus one restart: {log}"
    );
    assert!(
        log.contains("exit=signal=11 kind=abnormal"),
        "the crash must be recorded with its signal: {log}"
    );
    assert_eq!(
        log.matches("event=restart").count(),
        1,
        "exactly one restart line: {log}"
    );
    assert!(log.contains("decision=restart"), "{log}");
    assert!(
        log.contains("event=gate supervised_restart=on"),
        "a live keeper must open the gate before supervision starts: {log}"
    );
}

#[test]
fn exit_zero_does_not_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(vec![ExitObservation::code(0)], DeliberateExit::None);
    let (result, log) = run(dir.path(), &mut host, &LiveKeeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "exit 0 is intentional: {log}"
    );
    assert_eq!(host.spawns.load(Ordering::SeqCst), 1, "no restart: {log}");
    assert!(
        !log.contains("event=restart"),
        "an exit 0 must never write a restart line: {log}"
    );
    assert!(log.contains("kind=clean_exit"), "{log}");
}

#[test]
fn handover_decision_does_not_restart() {
    let dir = tempfile::tempdir().unwrap();
    // A handover predecessor retires on purpose; even a non-zero status must not restart it.
    let mut host = ScriptedHost::new(
        vec![ExitObservation::code(1)],
        DeliberateExit::HandoverDecision,
    );
    let (result, log) = run(dir.path(), &mut host, &LiveKeeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::HandoverDecision),
        "a handover decision is intentional: {log}"
    );
    assert_eq!(host.spawns.load(Ordering::SeqCst), 1, "no restart: {log}");
    assert_eq!(log.matches("event=restart").count(), 0, "{log}");
    assert!(log.contains("kind=handover"), "{log}");
}

#[test]
fn six_rapid_failures_stop_at_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![
            ExitObservation::code(1),
            ExitObservation::code(1),
            ExitObservation::code(1),
            ExitObservation::code(1),
            ExitObservation::code(1),
            ExitObservation::code(1),
        ],
        DeliberateExit::None,
    );
    let (result, log) = run(dir.path(), &mut host, &LiveKeeper);

    assert_eq!(
        result,
        StopReason::RestartLimitReached,
        "six failures inside the window must stop at the fifth restart: {log}"
    );
    assert_eq!(
        host.spawns.load(Ordering::SeqCst),
        MAX_RESTARTS_PER_WINDOW + 1,
        "one initial start plus five restarts: {log}"
    );
    assert_eq!(
        log.matches("event=restart").count(),
        MAX_RESTARTS_PER_WINDOW,
        "the cap is five restarts per window: {log}"
    );
    assert!(log.contains("reason=restart_limit"), "{log}");
    assert!(
        log.contains("event=banner"),
        "the stop must surface a banner: {log}"
    );
    assert!(log.contains("crashed 5 times in 10 minutes"), "{log}");
}

/// A live keeper that owns nothing is the plan's hazard state: restarting would drop every
/// session while the gate read "safe". It must refuse exactly as an absent keeper does, and
/// In single-daemon mode a live legacy keeper without ownership does not disable restart or emit a banner.
#[test]
fn a_live_keeper_without_ownership_allows_single_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(9), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let (result, log) = run(dir.path(), &mut host, &LiveKeeperWithoutOwnership);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(host.spawns.load(Ordering::SeqCst), 2, "{log}");
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("does not own new sessions"), "{log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
}

/// Mid-run keeper state changes do not block single-daemon crash recovery.
#[test]
fn ownership_lost_mid_run_still_restarts_single_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(11), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let keeper = KeeperLosesOwnershipAfterOneCheck(AtomicUsize::new(0));
    let (result, log) = run(dir.path(), &mut host, &keeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("event=gate supervised_restart=off"), "{log}");
}

#[test]
fn no_live_keeper_still_supervises_single_daemon_and_restarts_on_crash() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(9), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let (result, log) = run(dir.path(), &mut host, &NoKeeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(host.spawns.load(Ordering::SeqCst), 2, "{log}");
    assert_eq!(host.unattended.load(Ordering::SeqCst), 0, "{log}");
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("event=banner"), "{log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
}

/// A runtime another supervisor already owns gets nothing from this process: no daemon, no
/// banner, no claim. A healthy supervisor already serves it, so a second start would race the
/// instance lock and a banner would be a false statement about a working daemon.
#[test]
fn a_second_supervisor_starts_nothing_and_stays_silent() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::already_supervised(vec![ExitObservation::signaled(9)]);
    let (result, log) = run(dir.path(), &mut host, &LiveKeeper);

    assert_eq!(
        result,
        StopReason::AlreadySupervised,
        "a supervisor that lost the claim must stop: {log}"
    );
    assert_eq!(
        host.spawns.load(Ordering::SeqCst),
        0,
        "a second supervisor must start no daemon at all: {log}"
    );
    assert_eq!(
        host.unattended.load(Ordering::SeqCst),
        0,
        "the refusal path must not run either: {log}"
    );
    assert_eq!(
        log.matches("event=gate").count(),
        0,
        "no gate was decided, because nothing was supervised: {log}"
    );
    assert!(
        log.contains("event=refusal code=supervisor_already_running decision=stop"),
        "the claim refusal is on record: {log}"
    );
    assert!(
        log.contains("reason=already_supervised"),
        "the stop reason names the cause: {log}"
    );
    assert!(
        host.banners.is_empty(),
        "nothing may be shown to the user while another supervisor serves the runtime: {:?}",
        host.banners
    );
    assert!(
        !log.contains("decision=restart"),
        "a refused claim can never restart anything: {log}"
    );
}

/// The real claim, twice, on one runtime directory: the second acquisition fails with
/// `AlreadyRunning` and the first keeps ownership until it is dropped.
#[cfg(unix)]
#[test]
fn the_supervisor_claim_is_exclusive_and_released_by_drop() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");

    let first = SupervisorLock::acquire(&runtime).expect("the first claim must succeed");
    assert_eq!(first.path(), runtime.join(SUPERVISOR_LOCK_NAME));
    assert!(
        first.path().exists(),
        "the claim is a file, so a reader can see which runtime is supervised"
    );
    match SupervisorLock::acquire(&runtime) {
        Err(SupervisorClaimError::AlreadyRunning { path }) => {
            assert_eq!(path, runtime.join(SUPERVISOR_LOCK_NAME))
        }
        other => panic!("the second claim must be refused, got {other:?}"),
    }

    drop(first);
    SupervisorLock::acquire(&runtime)
        .expect("the claim must be reclaimable once its holder is gone");
}

/// A handover predecessor's durable decision record is what makes its exit a handover. The
/// record is matched on the committing pid and on the committed state, so a record left by an
/// earlier daemon - or by an aborted handover - never classifies a later exit.
#[cfg(unix)]
#[test]
fn a_committed_handover_record_classifies_the_exit_it_belongs_to() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path();
    let predecessor = 4242u32;

    assert_eq!(
        ProcessHost::handover_decision_for(runtime, predecessor),
        None,
        "no record yet"
    );

    let record = |predecessor_pid: u32, state: &str| {
        serde_json::json!({
            "transferId": format!("/tmp/x/legacy-{predecessor_pid}-1.sock"),
            "clientRequestId": "r",
            "predecessorPid": predecessor_pid,
            "predecessorEpoch": 7,
            "successorPid": 0,
            "successorEpoch": 0,
            "state": state,
            "fingerprint": "fp",
        })
    };
    let write = |name: &str, value: &serde_json::Value| {
        std::fs::write(runtime.join(name), serde_json::to_vec(value).unwrap()).unwrap();
    };

    // An aborted handover names this pid but never committed.
    write(
        &format!("legacy-{predecessor}-1.transaction"),
        &record(predecessor, "active"),
    );
    assert_eq!(
        ProcessHost::handover_decision_for(runtime, predecessor),
        None,
        "an abort decision is not a handover retirement"
    );

    // A committed record of an earlier daemon names another pid.
    write("legacy-99-1.transaction", &record(99, "retired"));
    assert_eq!(
        ProcessHost::handover_decision_for(runtime, predecessor),
        None,
        "another daemon's record must not classify this exit"
    );

    write(
        &format!("legacy-{predecessor}-2.transaction"),
        &record(predecessor, "retired"),
    );
    assert_eq!(
        ProcessHost::handover_decision_for(runtime, predecessor),
        Some(DeliberateExit::HandoverDecision),
        "a committed record for this pid is the durable handover evidence"
    );
    assert_eq!(
        ProcessHost::handover_decision_for(runtime, 7),
        None,
        "the same directory says nothing about a pid it has no record for"
    );
}

/// The banner must not outlive the state it describes: a later gate that opened supersedes a
/// refusal, while the single unattended start a refusal allows does not.
#[test]
fn a_banner_is_dropped_once_the_gate_opens_again() {
    let dir = tempfile::tempdir().unwrap();
    let log = RestartLog::at(dir.path().join(RESTART_LOG_NAME));
    let banner = RestartRefusal::NoLiveKeeper {
        detail: "no keeper socket".to_string(),
    }
    .banner();

    log.record_gate("no keeper socket", false).unwrap();
    log.record_refusal("no_live_keeper", "serve_once", "no keeper socket")
        .unwrap();
    log.record_banner(&banner).unwrap();
    log.record_unattended_start(11).unwrap();
    assert_eq!(
        log.latest_banner(),
        Some(banner.clone()),
        "the unsupervised daemon the banner describes is still the current state"
    );

    log.record_gate("supervised restart enabled", true).unwrap();
    assert_eq!(
        log.latest_banner(),
        None,
        "an open gate makes the old refusal false, so it must not be shown"
    );
}

/// A retired keeper disappearing mid-run does not stop single-daemon crash recovery.
#[test]
fn a_keeper_dying_mid_run_still_restarts_single_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(11), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let keeper = KeeperDiesAfterOneCheck(AtomicUsize::new(0));
    let (result, log) = run(dir.path(), &mut host, &keeper);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "{log}"
    );
    assert_eq!(host.spawns.load(Ordering::SeqCst), 2, "{log}");
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("event=gate supervised_restart=off"), "{log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
}

/// The gate itself: a keeper socket that nothing listens on is not a live keeper, so a stale
/// socket file left by a dead keeper never turns supervised restart on.
#[cfg(unix)]
#[test]
fn a_stale_keeper_socket_is_not_a_live_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    std::fs::write(&socket, b"stale").unwrap();
    let probe = KeeperSocketProbe::new(dir.path());

    assert_eq!(
        probe.probe_socket(),
        KeeperStatus::Absent {
            detail: format!("{} is not a socket", socket.display())
        }
    );
    assert!(supervised_restart_gate(&probe).is_err());
    assert!(supervised_restart_gate(&NoKeeper).is_err());
}

#[cfg(unix)]
fn hello_ack(
    request: &crate::daemon::keeper_client::KeeperFrame,
    payload: serde_json::Value,
) -> Vec<u8> {
    use crate::daemon::keeper_client::{KeeperFrame, KeeperKind};

    KeeperFrame::new(
        KeeperKind::HelloAck,
        request.request_id.clone(),
        request.frame_sequence,
        payload,
    )
    .encode()
}

/// A fake keeper: binds `socket`, answers `handshakes` connections with what `reply` returns, and
/// yields every request frame it read so a test can assert what the probe actually sent.
#[cfg(unix)]
fn serve_handshakes(
    socket: &Path,
    handshakes: usize,
    reply: impl Fn(&crate::daemon::keeper_client::KeeperFrame) -> Vec<u8> + Send + 'static,
) -> std::thread::JoinHandle<Vec<crate::daemon::keeper_client::KeeperFrame>> {
    use std::io::{Read as _, Write as _};

    use crate::daemon::keeper_client::{KeeperFrame, KEEPER_HEADER_BYTES};

    // Bound here, not in the thread: the probe must never race the bind.
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let mut requests = Vec::with_capacity(handshakes);
        for _ in 0..handshakes {
            let (mut stream, _) = listener.accept().expect("probe connects");
            let mut header = [0u8; KEEPER_HEADER_BYTES];
            stream.read_exact(&mut header).expect("handshake header");
            let payload_len =
                u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
            let mut bytes = vec![0u8; KEEPER_HEADER_BYTES + payload_len];
            bytes[..KEEPER_HEADER_BYTES].copy_from_slice(&header);
            stream
                .read_exact(&mut bytes[KEEPER_HEADER_BYTES..])
                .expect("handshake payload");
            let request = KeeperFrame::decode(&bytes).expect("the probe sends one valid frame");
            let answer = reply(&request);
            if !answer.is_empty() {
                stream.write_all(&answer).expect("handshake answer");
            }
            requests.push(request);
        }
        requests
    })
}

#[cfg(unix)]
fn absent_detail(status: KeeperStatus) -> String {
    match status {
        KeeperStatus::Absent { detail } => detail,
        KeeperStatus::Live { pid } => panic!("expected Absent, got Live {{ pid: {pid:?} }}"),
    }
}

#[cfg(unix)]
fn ack_payload() -> serde_json::Value {
    serde_json::json!({
        "protocolMajor": crate::daemon::keeper_client::KEEPER_PROTOCOL_MAJOR,
        "protocolMinor": 0,
        "keeperVersion": "1.2.3",
        "pid": std::process::id(),
    })
}

/// A keeper that completes the handshake is the only state in which the gate opens, and its
/// reported pid is what the supervisor records.
#[cfg(unix)]
#[test]
fn a_keeper_that_answers_the_handshake_opens_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 2, |request| hello_ack(request, ack_payload()));
    // The handshake alone must not open the gate; a keeper that owns new sessions is what does.
    let table = dir
        .path()
        .join(crate::daemon::keeper_session::OWNERSHIP_FILE_NAME);
    crate::daemon::keeper_session::OwnershipStore::at(&table)
        .set_keeper_enabled(true)
        .unwrap();
    let probe = KeeperSocketProbe::new(dir.path()).with_ownership_table(&table);

    assert_eq!(
        probe.probe_socket(),
        KeeperStatus::Live {
            pid: Some(std::process::id())
        }
    );
    assert!(supervised_restart_gate(&probe).is_ok());
    let requests = server.join().expect("fake keeper");
    assert_eq!(
        requests.len(),
        2,
        "one HELLO per probe, and the gate probes too"
    );
    for request in requests {
        assert_eq!(
            request.kind,
            crate::daemon::keeper_client::KeeperKind::Hello,
            "readiness must be asked with HELLO, the one verb with no session side effect"
        );
        assert_eq!(
            request
                .payload
                .get("protocolMajor")
                .and_then(serde_json::Value::as_u64),
            Some(u64::from(
                crate::daemon::keeper_client::KEEPER_PROTOCOL_MAJOR
            ))
        );
        assert!(
            request.payload.get("sessionId").is_none()
                && request.payload.get("epoch").is_none()
                && request.payload.get("requestId").is_none(),
            "the probe must never name a session or fence an epoch: {}",
            request.payload
        );
    }
}

/// The seam F1 was: a real, complete, kernel-corroborated handshake with a table that does not
/// route new sessions to the keeper. Presence is proven and the gate must still refuse, because
/// a restart would drop the direct-owned sessions the keeper never held.
#[cfg(unix)]
#[test]
fn a_responding_keeper_that_owns_no_sessions_keeps_the_gate_closed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 2, |request| hello_ack(request, ack_payload()));
    let table = dir
        .path()
        .join(crate::daemon::keeper_session::OWNERSHIP_FILE_NAME);
    crate::daemon::keeper_session::OwnershipStore::at(&table)
        .set_keeper_enabled(false)
        .unwrap();
    let probe = KeeperSocketProbe::new(dir.path()).with_ownership_table(&table);

    assert!(
        probe.probe_socket().is_live(),
        "the keeper must be genuinely reachable for this case to mean anything"
    );
    let refusal = supervised_restart_gate(&probe).expect_err("ownership is absent");
    assert_eq!(refusal.token(), "no_keeper_ownership");
    assert!(
        refusal.banner().contains("does not own new sessions"),
        "the banner must name ownership: {}",
        refusal.banner()
    );
    let _ = server.join().expect("fake keeper");
}

/// An absent table is the common case for a user who never enabled the keeper, and it must read
/// as "not owned" rather than as an error that opens the gate.
#[cfg(unix)]
#[test]
fn a_missing_ownership_table_is_not_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 2, |request| hello_ack(request, ack_payload()));
    let probe = KeeperSocketProbe::new(dir.path())
        .with_ownership_table(dir.path().join("absent-pty-ownership.json"));

    assert!(probe.probe_socket().is_live());
    assert!(supervised_restart_gate(&probe).is_err());
    let _ = server.join().expect("fake keeper");
}

/// A same-uid socket that accepts the connection and then says nothing is exactly what the old
/// connect-only probe mistook for a keeper. It must never open the gate, and must not hang.
#[cfg(unix)]
#[test]
fn a_silent_same_uid_listener_never_opens_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("probe connects");
        // Held until the probe gives up, so the refusal is a deadline and not an early EOF.
        let _ = released.recv();
        drop(stream);
    });
    let probe = KeeperSocketProbe::new(dir.path());
    let started = Instant::now();
    let status = probe.probe_socket();
    let elapsed = started.elapsed();
    let _ = release.send(());
    holder.join().expect("silent listener");

    let detail = absent_detail(status);
    assert!(
        detail.contains("did not send its header"),
        "a listener that never answers must be refused by the deadline: {detail}"
    );
    assert!(
        elapsed < KEEPER_PROBE_TIMEOUT * 8,
        "the probe must be bounded, took {elapsed:?}"
    );
    assert!(supervised_restart_gate(&probe).is_err());
}

#[cfg(unix)]
#[test]
fn a_keeper_of_another_protocol_major_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        let mut payload = ack_payload();
        payload["protocolMajor"] = serde_json::json!(2);
        hello_ack(request, payload)
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("protocol major 2"),
        "an incompatible generation must be named, not trusted: {detail}"
    );
    assert!(supervised_restart_gate(&probe).is_err());
}

#[cfg(unix)]
#[test]
fn an_answer_correlated_to_another_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        use crate::daemon::keeper_client::{KeeperFrame, KeeperKind};

        KeeperFrame::new(
            KeeperKind::HelloAck,
            "11111111-1111-4111-8111-111111111111",
            request.frame_sequence + 1,
            ack_payload(),
        )
        .encode()
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("outstanding"),
        "an uncorrelated answer is not this keeper's: {detail}"
    );
    assert!(supervised_restart_gate(&probe).is_err());
}

/// The keeper names its pid, so the kernel's peer pid can contradict a process that merely
/// pretends to be the keeper.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_keeper_claiming_another_pid_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        let mut payload = ack_payload();
        payload["pid"] = serde_json::json!(std::process::id() + 1);
        hello_ack(request, payload)
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("kernel reports"),
        "the reported pid must agree with the kernel's peer pid: {detail}"
    );
    assert!(supervised_restart_gate(&probe).is_err());
}

#[cfg(unix)]
#[test]
fn a_handshake_answer_without_a_pid_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        let mut payload = ack_payload();
        payload.as_object_mut().unwrap().remove("pid");
        hello_ack(request, payload)
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("no usable pid"),
        "a keeper that cannot be identified is not live: {detail}"
    );
}

#[cfg(unix)]
#[test]
fn a_refused_handshake_keeps_the_gate_closed() {
    use crate::daemon::keeper_client::{KeeperFrame, KeeperKind};

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        KeeperFrame::new(
            KeeperKind::Error,
            request.request_id.clone(),
            request.frame_sequence,
            serde_json::json!({
                "code": "BAD_FRAME",
                "message": "protocol major 7 is not supported",
            }),
        )
        .encode()
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("protocol major 7"),
        "the keeper's own refusal must reach the log verbatim: {detail}"
    );
    assert!(supervised_restart_gate(&probe).is_err());
}

#[cfg(unix)]
#[test]
fn a_socket_that_answers_garbage_is_not_a_live_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let server = serve_handshakes(&socket, 1, |request| {
        let mut bytes = hello_ack(request, ack_payload());
        bytes[0..4].copy_from_slice(b"XXXX");
        bytes
    });
    let probe = KeeperSocketProbe::new(dir.path());

    let detail = absent_detail(probe.probe_socket());
    server.join().expect("fake keeper");
    assert!(
        detail.contains("magic"),
        "a non-keeper must be refused by framing, not trusted: {detail}"
    );
}

#[test]
fn an_unrecorded_signal_death_is_abnormal_and_exit_zero_is_not() {
    for signal in [11, 9, 15] {
        assert_eq!(
            classify_exit(ExitObservation::signaled(signal), DeliberateExit::None),
            ExitKind::Abnormal,
            "signal {signal} is a crash"
        );
    }
    assert_eq!(
        classify_exit(ExitObservation::code(0), DeliberateExit::None),
        ExitKind::Intentional(DeliberateExit::CleanExit)
    );
    assert_eq!(
        classify_exit(ExitObservation::code(2), DeliberateExit::None),
        ExitKind::Abnormal
    );
    assert_eq!(
        classify_exit(ExitObservation::code(0), DeliberateExit::RequestedUpgrade),
        ExitKind::Intentional(DeliberateExit::RequestedUpgrade)
    );
}

#[test]
fn backoff_doubles_and_is_capped() {
    let policy = RestartPolicy {
        base_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(10),
        ..RestartPolicy::default()
    };
    assert_eq!(policy.backoff(1), Duration::from_secs(1));
    assert_eq!(policy.backoff(2), Duration::from_secs(2));
    assert_eq!(policy.backoff(3), Duration::from_secs(4));
    assert_eq!(policy.backoff(4), Duration::from_secs(8));
    assert_eq!(policy.backoff(5), Duration::from_secs(10));
    assert_eq!(policy.backoff(64), Duration::from_secs(10));
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
    let map: std::collections::HashMap<String, std::ffi::OsString> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), std::ffi::OsString::from(*value)))
        .collect();
    move |key| map.get(key).cloned()
}

/// The QA knob shortens only `base_backoff`, and only inside an isolated runtime.
#[test]
fn only_an_isolated_runtime_may_shorten_the_base_backoff() {
    let production = RestartPolicy::default();

    let qa = RestartPolicy::resolve(&env_of(&[
        ("FERRYX_RUNTIME_DIR", "/tmp/ferryx-qa-fixture"),
        (QA_BACKOFF_ENV, "5"),
    ]));
    assert_eq!(
        qa.base_backoff,
        Duration::from_millis(5),
        "the harness knob applies"
    );
    assert_eq!(
        qa.max_restarts, production.max_restarts,
        "the budget is never tunable"
    );
    assert_eq!(qa.window, production.window, "the window is never tunable");
    assert_eq!(
        qa.max_backoff, production.max_backoff,
        "the cap is never tunable"
    );
    assert_eq!(
        (1..=6)
            .map(|attempt| qa.backoff(attempt))
            .collect::<Vec<_>>(),
        vec![
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(40),
            Duration::from_millis(80),
            Duration::from_millis(160),
        ],
        "the harness still measures a real doubling sequence"
    );

    for (label, env) in [
        ("no isolated runtime", env_of(&[(QA_BACKOFF_ENV, "5")])),
        ("an empty override", env_of(&[("FERRYX_RUNTIME_DIR", "")])),
        (
            "a zero",
            env_of(&[("FERRYX_DATA_DIR", "/tmp/fixture"), (QA_BACKOFF_ENV, "0")]),
        ),
        (
            "nonsense",
            env_of(&[
                ("FERRYX_SESSION_DIR", "/tmp/fixture"),
                (QA_BACKOFF_ENV, "fast"),
            ]),
        ),
        (
            "an absent knob",
            env_of(&[("FERRYX_RUNTIME_DIR", "/tmp/fixture")]),
        ),
    ] {
        assert_eq!(
            RestartPolicy::resolve(&env).base_backoff,
            production.base_backoff,
            "{label} must fall back to the production backoff"
        );
    }
}

/// The refusal banner is retrievable verbatim through `latest_banner`.
#[test]
fn the_recorded_banner_is_read_back_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let log = RestartLog::at(dir.path().join(RESTART_LOG_NAME));
    assert_eq!(log.latest_banner(), None, "an absent log carries no banner");

    let banner = RestartRefusal::NoLiveKeeper {
        detail: "no keeper socket at /tmp/x/keeper.sock".to_string(),
    }
    .banner();
    log.record_gate(&banner, false).unwrap();
    log.record_stop(&StopReason::NoLiveKeeper, 0).unwrap();
    log.record_banner(&banner).unwrap();
    log.record_stop(&StopReason::RestartLimitReached, 5)
        .unwrap();

    assert_eq!(
        log.latest_banner(),
        Some(banner),
        "the newest banner line wins and is not reworded by the reader"
    );
}

/// Todo 8: the restart gate no longer depends on the retired keeper. With no keeper at all and
/// the startup wait never polling, one SIGKILL must be answered by exactly one supervised
/// restart, and the restart must deliver a live daemon (its later clean exit ends the loop).
#[test]
fn crash_restart_gate_needs_no_keeper_and_recovers_from_sigkill() {
    let dir = tempfile::tempdir().unwrap();
    struct NeverPolled;
    impl KeeperPresence for NeverPolled {
        fn live_keeper(&self) -> KeeperStatus {
            panic!("single-daemon supervision must never probe a keeper");
        }
    }
    let mut host = ScriptedHost::new(
        vec![ExitObservation::signaled(9), ExitObservation::code(0)],
        DeliberateExit::None,
    );
    let (result, log) = run_waiting(dir.path(), &mut host, &NeverPolled, Duration::ZERO);

    assert_eq!(
        result,
        StopReason::IntentionalExit(DeliberateExit::CleanExit),
        "the restarted daemon's clean exit ends supervision: {log}"
    );
    assert_eq!(
        host.spawns.load(Ordering::SeqCst),
        2,
        "one initial start plus exactly one crash restart: {log}"
    );
    assert_eq!(
        host.unattended.load(Ordering::SeqCst),
        0,
        "no keeper-less serve-once path remains: {log}"
    );
    assert!(log.contains("event=gate supervised_restart=on"), "{log}");
    assert!(!log.contains("supervised_restart=off"), "{log}");
    assert!(log.contains("exit=signal=9 kind=abnormal"), "{log}");
    assert_eq!(log.matches("event=restart").count(), 1, "{log}");
    assert!(!log.contains("event=banner"), "no refusal banner: {log}");
    assert!(host.banners.is_empty(), "{:?}", host.banners);
}

/// Todo 8: the banner the restart limit writes instructs the user and never blames the retired
/// keeper, whatever the legacy refusal detail strings said.
#[test]
fn restart_limit_banner_instructs_without_blaming_the_keeper() {
    let banner = restart_limit_banner(&RestartPolicy::default());
    assert!(
        banner.contains("Quit and reopen Ferryx"),
        "user action: {banner}"
    );
    for retired in ["keeper", "PTY keeper"] {
        assert!(
            !banner.to_lowercase().contains(&retired.to_lowercase()),
            "the retired keeper is never named: {banner}"
        );
    }

    let refusal_banner = RestartRefusal::NoLiveKeeper {
        detail: "no live PTY keeper is registered".to_string(),
    }
    .banner();
    assert!(
        refusal_banner.contains("Quit and reopen Ferryx"),
        "user action: {refusal_banner}"
    );
    for retired in ["keeper", "PTY keeper"] {
        assert!(
            !refusal_banner
                .to_lowercase()
                .contains(&retired.to_lowercase()),
            "the retired keeper is never named: {refusal_banner}"
        );
    }
}

#[cfg(unix)]
#[test]
fn handover_successor_is_admitted_without_consuming_request_and_rejects_foreign_or_expired() {
    use crate::daemon::handover_request::{request_path, write_request, HandoverRequest};

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path();
    let _predecessor_lock = SupervisorLock::acquire(runtime).unwrap();

    let key = "2026.1127.2-deadbeef";
    let req = HandoverRequest::new(
        runtime.join("legacy-4242.sock"),
        4242,
        1_000,
        7,
        key.to_string(),
        runtime.join("ferryx"),
        5_000,
    );
    write_request(runtime, &req).unwrap();

    let alive = |pid: u32| (pid == 4242).then_some(1_000);
    let dead = |_pid: u32| None;

    // Valid request for this generation admits the handover successor and leaves the file
    // intact for the child `--daemon` to consume via `take_startup_request`.
    assert!(ProcessHost::has_authorized_handover_request(
        runtime,
        Some(key),
        6_000,
        &alive,
    ));
    assert!(
        request_path(runtime).exists(),
        "supervisor must not consume handover-request.json before spawning --daemon"
    );

    // Wrong generation, expired request, or dead predecessor must still be refused.
    assert!(!ProcessHost::has_authorized_handover_request(
        runtime,
        Some("2026.1127.2-other"),
        6_000,
        &alive,
    ));
    assert!(!ProcessHost::has_authorized_handover_request(
        runtime,
        Some(key),
        req.expires_at_unix_ms,
        &alive,
    ));
    assert!(!ProcessHost::has_authorized_handover_request(
        runtime,
        Some(key),
        6_000,
        &dead,
    ));
}

#[cfg(unix)]
#[test]
fn handover_successor_reclaims_supervisor_lock_after_predecessor_retires() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path();
    let predecessor_lock = SupervisorLock::acquire(runtime).unwrap();

    let mut successor = ProcessHost {
        exe: runtime.join("ferryx"),
        runtime_dir: runtime.to_path_buf(),
        child: None,
        claim: None,
    };
    // While predecessor holds the lock, try_reclaim_supervisor_lock stays None.
    successor.try_reclaim_supervisor_lock();
    assert!(successor.claim.is_none());

    // Once predecessor supervisor retires and drops its lock, successor claims it and blocks
    // any third supervisor from taking ownership.
    drop(predecessor_lock);
    successor.try_reclaim_supervisor_lock();
    assert!(successor.claim.is_some());
    assert!(matches!(
        SupervisorLock::acquire(runtime),
        Err(SupervisorClaimError::AlreadyRunning { .. })
    ));
}

#[cfg(unix)]
#[test]
fn stale_gui_session_owner_admits_live_gui_supervisor_past_lock() {
    use crate::daemon::owner_admission::{write_record_atomic, OwnerRecord, OWNER_FILE};

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path();
    let _predecessor_lock = SupervisorLock::acquire(runtime).unwrap();

    let alive = |pid: u32| (pid == 4451).then_some(100);
    let reused_pid = |pid: u32| (pid == 4451).then_some(200);
    let dead = |_pid: u32| None;

    // Without owner.json, stale-GUI takeover must stay closed.
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        true,
        &alive,
    ));

    let owner = OwnerRecord {
        pid: 4451,
        start_time: 100,
        generation_key: "2026.1228.1-25f6f80a".to_string(),
        epoch: 1,
        supervisor_pid: None,
        supervisor_start_time: None,
        audit_session_id: Some(100_002),
        continuity: false,
    };
    write_record_atomic(&runtime.join(OWNER_FILE), &owner).unwrap();

    // Live owner in an older audit session + live GUI supervisor in a new session -> admitted.
    assert!(ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        true,
        &alive,
    ));

    // Non-GUI supervisor, same audit session, missing candidate asid, self pid, or dead/reused
    // owner must all be refused.
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        false,
        &alive,
    ));
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_002),
        true,
        &alive,
    ));
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime, 9999, None, true, &alive,
    ));
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        4451,
        Some(100_003),
        true,
        &alive,
    ));
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        true,
        &reused_pid,
    ));
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        true,
        &dead,
    ));

    // Legacy owner.json without audit_session_id must not trigger stale-GUI takeover.
    let legacy_owner = OwnerRecord {
        audit_session_id: None,
        ..owner
    };
    write_record_atomic(&runtime.join(OWNER_FILE), &legacy_owner).unwrap();
    assert!(!ProcessHost::has_stale_gui_session_owner(
        runtime,
        9999,
        Some(100_003),
        true,
        &alive,
    ));
}
