use super::*;
use crate::daemon::protocol::RetireSessionOutcome;
use crate::daemon::session_service::predecessor_retire::{self as retire, PredecessorSignal, RetireTimings};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::AtomicUsize;

/// Real waits stay bounded by the test signal: the stand-in is gone before the first poll.
const FAST: RetireTimings = RetireTimings {
    exit_timeout: Duration::from_secs(5),
    poll_interval: Duration::from_millis(10),
    respawn_window: Duration::ZERO,
};

type HelperReads = tokio::sync::mpsc::UnboundedSender<
    Result<crate::ssh::bridge::ReadResult, crate::ssh::bridge::BridgeError>,
>;

/// A daemon generation whose SSH transport is the in-memory retry helper.
struct Generation {
    daemon: Arc<DaemonServer>,
    _reads: HelperReads,
}

fn generation(root: &Path) -> Generation {
    let (reads, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (_, inner_reads) = tokio::sync::mpsc::unbounded_channel();
    let helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(inner_reads),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(receiver),
    });
    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(RetryConnector(helper))));
    let daemon = Arc::new(DaemonServer::new_with_terminal_service(
        Some(root.join("config")), Some(root.join("auth")), Some(terminals),
    ));
    Generation { daemon, _reads: reads }
}

/// The predecessor process: a child whose pid names the in-process predecessor's socket, so the
/// pid, its start time and its death are all real.
struct StandIn {
    pid: u32,
    start: u64,
    child: std::sync::Mutex<Option<std::process::Child>>,
}

impl StandIn {
    fn spawn() -> Self {
        let child = std::process::Command::new("/bin/sleep").arg("300").spawn().unwrap();
        let pid = child.id();
        let start = crate::daemon::supervisor_peer::proc_info(pid).unwrap().start;
        Self { pid, start, child: std::sync::Mutex::new(Some(child)) }
    }

    fn alive(&self) -> bool {
        self.child.lock().unwrap().is_some()
    }

    fn exit(&self) {
        if let Some(mut child) = self.child.lock().unwrap().take() {
            // SAFETY: SIGTERM to our own live, unreaped child.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            child.wait().unwrap();
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.exit();
    }
}

/// The predecessor generation served on `legacy-<stand-in pid>-1.sock` until stopped.
struct Predecessor {
    generation: Generation,
    stand_in: StandIn,
    socket: PathBuf,
    stop: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    _dir: tempfile::TempDir,
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix("fxpr").tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn predecessor(dir: tempfile::TempDir) -> Predecessor {
    let generation = generation(dir.path());
    let stand_in = StandIn::spawn();
    let socket = dir.path().join(format!("legacy-{}-1.sock", stand_in.pid));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = Arc::clone(&generation.daemon);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let daemon = Arc::clone(&serving);
                        tokio::spawn(async move { daemon.handle_client(stream).await });
                    }
                    Err(_) => break,
                },
            }
        }
    });
    Predecessor { generation, stand_in, socket, stop: std::sync::Mutex::new(Some(stop)), _dir: dir }
}

impl Predecessor {
    fn daemon(&self) -> &Arc<DaemonServer> {
        &self.generation.daemon
    }

    /// What SIGTERM does to a real predecessor: its listener closes and its process exits.
    fn exit(&self) {
        drop(self.stop.lock().unwrap().take());
        self.stand_in.exit();
    }
}

/// The successor shares the predecessor's config, so both read one `remote_sessions.json`.
fn successor_of(predecessor: &Predecessor, routed: &[&str]) -> (Generation, Arc<crate::daemon::proxy::LegacyPeer>) {
    let successor = generation(predecessor._dir.path());
    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        predecessor.socket.clone(),
        routed.iter().map(|id| (*id).to_owned()).collect(),
    ));
    successor.daemon.session_router.add_legacy_peer(Arc::clone(&peer));
    (successor, peer)
}

fn persist_records(daemon: &DaemonServer, ids: &[&str]) {
    let mut saved = crate::session::PersistedWorkspaceSession { version: 3, ..Default::default() };
    let records: Vec<_> = ids.iter().map(|id| handover_persistence_record(id, "existing-target")).collect();
    saved.extra.insert("remoteSessions".into(), serde_json::Value::Array(records));
    crate::session::save_session_to_path(&daemon.remote_sessions_path, &saved).unwrap();
}

/// The predecessor runs `id` as a live SSH session.
fn hold_ssh(daemon: &DaemonServer, id: &str) {
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
        serde_json::from_value(handover_persistence_record(id, "existing-target")["descriptor"].clone()).unwrap();
    daemon.terminal_service.remote().restore(descriptor).unwrap();
}

/// Counts every signal and, unless told otherwise, makes the predecessor exit the way SIGTERM
/// would. It never sends anything to any other process.
struct TestSignal {
    calls: AtomicUsize,
    target: Arc<Predecessor>,
    exits: bool,
    respawned: Vec<u32>,
}

impl TestSignal {
    fn new(target: &Arc<Predecessor>) -> Arc<Self> {
        Arc::new(Self { calls: AtomicUsize::new(0), target: Arc::clone(target), exits: true, respawned: Vec::new() })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PredecessorSignal for TestSignal {
    fn terminate(&self, pid: u32) -> std::io::Result<()> {
        assert_eq!(pid, self.target.stand_in.pid, "only the confirmed predecessor is ever signalled");
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.exits {
            self.target.exit();
        }
        Ok(())
    }

    /// The in-process predecessor serves its socket from this test process, standing in for `pid`.
    fn peer_pid(&self, stream: &tokio::net::UnixStream) -> Option<u32> {
        crate::daemon::supervisor_peer::peer_pid(stream.as_raw_fd())
            .map(|pid| if pid == std::process::id() { self.target.stand_in.pid } else { pid })
    }

    fn pids_running(&self, _executable: &Path) -> Vec<u32> {
        if self.calls() == 0 { Vec::new() } else { self.respawned.clone() }
    }
}

async fn retire_with(
    successor: &Generation,
    pid: u32,
    start: u64,
    confirm: &[&str],
    signal: &Arc<TestSignal>,
) -> DaemonResponse {
    successor.daemon.session_service.retire_predecessor_with(
        pid,
        start,
        confirm.iter().map(|id| (*id).to_owned()).collect(),
        &successor.daemon.paired_hosts,
        Arc::clone(signal) as Arc<dyn PredecessorSignal>,
        FAST,
    ).await
}

fn refused(response: &DaemonResponse) -> (Option<&str>, Option<&serde_json::Value>) {
    match response {
        DaemonResponse::Error { code, details, .. } => (code.as_deref(), details.as_ref()),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn session_ids(details: Option<&serde_json::Value>) -> Vec<String> {
    serde_json::from_value(details.unwrap()["sessionIds"].clone()).unwrap()
}

/// Every refusal leaves the predecessor exactly as it was: alive, still routed, nothing signalled.
fn assert_untouched(predecessor: &Predecessor, successor: &Generation, signal: &TestSignal) {
    assert_eq!(signal.calls(), 0, "a refusal must never signal the predecessor");
    assert!(predecessor.stand_in.alive());
    assert_eq!(successor.daemon.session_router.legacy_peers().len(), 1);
}

#[tokio::test]
async fn retire_refuses_missing_retained_record_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    hold_ssh(predecessor.daemon(), "unrecorded-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["unrecorded-ssh"]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &["unrecorded-ssh"], &signal).await;

    let (code, details) = refused(&response);
    assert_eq!(code, Some(retire::RETAINED_RECORD_MISSING));
    assert_eq!(session_ids(details), vec!["unrecorded-ssh"]);
    assert_untouched(&predecessor, &successor, &signal);
    assert!(!successor.daemon.terminal_service.remote().contains("unrecorded-ssh"));
}

#[tokio::test]
async fn retire_refuses_changed_session_list_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["listed-ssh"]);
    hold_ssh(predecessor.daemon(), "listed-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["listed-ssh"]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &[], &signal).await;

    let (code, details) = refused(&response);
    assert_eq!(code, Some(retire::SESSIONS_CHANGED));
    assert_eq!(session_ids(details), vec!["listed-ssh"]);
    assert_untouched(&predecessor, &successor, &signal);
    let extra = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &["listed-ssh", "other"], &signal).await;
    assert_eq!(refused(&extra).0, Some(retire::SESSIONS_CHANGED));
    assert_untouched(&predecessor, &successor, &signal);
}

#[tokio::test]
async fn retire_refuses_predecessor_with_local_pty_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    let (pty, _output) = predecessor.daemon().terminal_service.pty_manager()
        .spawn(portable_pty::CommandBuilder::new("/bin/cat"), 80, 24)
        .expect("spawn a live pty session");
    let (successor, _peer) = successor_of(&predecessor, &[pty.as_str()]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &[pty.as_str()], &signal).await;

    let (code, details) = refused(&response);
    assert_eq!(code, Some(retire::PREDECESSOR_HAS_LOCAL_SESSIONS));
    assert_eq!(session_ids(details), vec![pty.clone()]);
    assert_untouched(&predecessor, &successor, &signal);
    predecessor.daemon().terminal_service.close_session(&pty).await.unwrap();
}

#[tokio::test]
async fn retire_refuses_reused_pid_start_mismatch_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["ssh"]);
    hold_ssh(predecessor.daemon(), "ssh");
    let (successor, _peer) = successor_of(&predecessor, &["ssh"]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start + 1, &["ssh"], &signal).await;

    assert_eq!(refused(&response).0, Some(retire::PREDECESSOR_IDENTITY));
    assert_untouched(&predecessor, &successor, &signal);
}

#[tokio::test]
async fn retire_refuses_pid_that_is_not_a_routed_predecessor_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    let (successor, _peer) = successor_of(&predecessor, &[]);
    let signal = TestSignal::new(&predecessor);
    let unrelated = StandIn::spawn();

    for pid in [unrelated.pid, std::process::id()] {
        let start = crate::daemon::supervisor_peer::proc_info(pid).unwrap().start;
        let response = retire_with(&successor, pid, start, &[], &signal).await;
        assert_eq!(refused(&response).0, Some(retire::PREDECESSOR_NOT_FOUND));
    }
    assert_untouched(&predecessor, &successor, &signal);
    assert!(unrelated.alive());
}

#[tokio::test]
async fn retire_adopts_every_session_a_draining_predecessor_releases_without_signal() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["drain-a", "drain-b"]);
    hold_ssh(predecessor.daemon(), "drain-a");
    hold_ssh(predecessor.daemon(), "drain-b");
    predecessor.daemon().handover_manager.set_retirement_action(|| {});
    predecessor.daemon().handover_manager.force_prepared_for_test(predecessor.socket.clone());
    predecessor.daemon().handover_manager.commit_handover(&predecessor.daemon().terminal_service).unwrap();
    let (successor, _peer) = successor_of(&predecessor, &["drain-a", "drain-b"]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &["drain-b", "drain-a"], &signal).await;

    let DaemonResponse::RetirePredecessorOk { results } = response else { panic!("{response:?}") };
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result.outcome == RetireSessionOutcome::Drained && result.code.is_none()), "{results:?}");
    assert_eq!(signal.calls(), 0, "a fully drained predecessor retires itself");
    assert!(predecessor.stand_in.alive());
    assert!(successor.daemon.terminal_service.remote().contains("drain-a"));
    assert!(successor.daemon.terminal_service.remote().contains("drain-b"));
    assert!(successor.daemon.session_router.legacy_peers().is_empty());
    successor.daemon.terminal_service.remote().close("drain-a").await.unwrap();
    successor.daemon.terminal_service.remote().close("drain-b").await.unwrap();
}

#[tokio::test]
async fn retire_signals_pre_drain_predecessor_once_and_restores_its_sessions_here() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["kept-ssh"]);
    hold_ssh(predecessor.daemon(), "kept-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["kept-ssh"]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &["kept-ssh"], &signal).await;

    let DaemonResponse::RetirePredecessorOk { results } = response else { panic!("{response:?}") };
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].session_id, "kept-ssh");
    assert_eq!(results[0].outcome, RetireSessionOutcome::Restored, "{results:?}");
    assert_eq!(signal.calls(), 1);
    assert!(!predecessor.stand_in.alive());
    assert!(successor.daemon.session_router.find_legacy_peer_for_session("kept-ssh").is_none());
    assert!(successor.daemon.session_router.legacy_peers().is_empty());
    let details = request_response(
        &successor.daemon,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"kept-ssh"}),
    ).await;
    match details {
        DaemonResponse::RemoteSessionDetailsOk { details: Some(details), .. } => {
            assert_eq!(details.descriptor.backend_session_id, "kept-ssh");
            assert_eq!(details.descriptor.target.backend_session_id, "existing-target");
        }
        other => panic!("the successor must answer for the restored session: {other:?}"),
    }
    successor.daemon.terminal_service.remote().close("kept-ssh").await.unwrap();
}

#[tokio::test]
async fn retire_signals_idle_predecessor_once_and_prunes_its_route() {
    let predecessor = Arc::new(predecessor(private_dir()));
    let (successor, _peer) = successor_of(&predecessor, &[]);
    let signal = TestSignal::new(&predecessor);

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &[], &signal).await;

    let DaemonResponse::RetirePredecessorOk { results } = response else { panic!("{response:?}") };
    assert!(results.is_empty());
    assert_eq!(signal.calls(), 1);
    assert!(!predecessor.stand_in.alive());
    assert!(successor.daemon.session_router.legacy_peers().is_empty());
    let listed = successor.daemon.session_service.list_predecessors().await;
    assert!(matches!(listed, DaemonResponse::ListPredecessorsOk { ref predecessors } if predecessors.is_empty()), "{listed:?}");
}

#[tokio::test]
async fn retire_reports_still_alive_and_never_escalates_when_predecessor_ignores_sigterm() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["stubborn-ssh"]);
    hold_ssh(predecessor.daemon(), "stubborn-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["stubborn-ssh"]);
    let signal = Arc::new(TestSignal {
        calls: AtomicUsize::new(0), target: Arc::clone(&predecessor), exits: false, respawned: Vec::new(),
    });
    let timings = RetireTimings { exit_timeout: Duration::from_millis(50), ..FAST };

    let response = successor.daemon.session_service.retire_predecessor_with(
        predecessor.stand_in.pid, predecessor.stand_in.start, vec!["stubborn-ssh".into()],
        &successor.daemon.paired_hosts, Arc::clone(&signal) as Arc<dyn PredecessorSignal>, timings,
    ).await;

    assert_eq!(refused(&response).0, Some(retire::PREDECESSOR_STILL_ALIVE));
    assert_eq!(signal.calls(), 1, "one SIGTERM and nothing stronger");
    assert!(predecessor.stand_in.alive());
    assert!(!successor.daemon.terminal_service.remote().contains("stubborn-ssh"));
    assert!(successor.daemon.session_router.find_legacy_peer_for_session("stubborn-ssh").is_some());
}

#[tokio::test]
async fn retire_refuses_to_restore_when_the_predecessor_is_started_again() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["respawn-ssh"]);
    hold_ssh(predecessor.daemon(), "respawn-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["respawn-ssh"]);
    let signal = Arc::new(TestSignal {
        calls: AtomicUsize::new(0), target: Arc::clone(&predecessor), exits: true, respawned: vec![u32::MAX - 1],
    });

    let response = retire_with(&successor, predecessor.stand_in.pid, predecessor.stand_in.start, &["respawn-ssh"], &signal).await;

    assert_eq!(refused(&response).0, Some(retire::PREDECESSOR_RESPAWNED));
    assert_eq!(signal.calls(), 1);
    assert!(!successor.daemon.terminal_service.remote().contains("respawn-ssh"));
}

#[tokio::test]
async fn list_predecessors_reports_the_live_generation_and_its_own_sessions() {
    let predecessor = Arc::new(predecessor(private_dir()));
    persist_records(predecessor.daemon(), &["listed-ssh"]);
    hold_ssh(predecessor.daemon(), "listed-ssh");
    let (successor, _peer) = successor_of(&predecessor, &["listed-ssh"]);

    let response = request_response(&successor.daemon, serde_json::json!({"type":"listPredecessors"})).await;

    let DaemonResponse::ListPredecessorsOk { predecessors } = response else { panic!("{response:?}") };
    assert_eq!(predecessors.len(), 1);
    assert_eq!(predecessors[0].pid, predecessor.stand_in.pid);
    assert_eq!(predecessors[0].start, predecessor.stand_in.start);
    assert_eq!(predecessors[0].session_ids, vec!["listed-ssh".to_owned()]);
    assert_eq!(predecessors[0].version, None, "/bin/sleep is not a staged daemon runtime");
}

#[tokio::test]
async fn predecessor_retirement_is_advertised_on_unix_local_transport() {
    let dir = private_dir();
    let daemon = generation(dir.path());

    let response = request_response(&daemon.daemon, serde_json::json!({"type":"getCapabilities"})).await;

    let DaemonResponse::CapabilitiesOk { capabilities } = response else { panic!("{response:?}") };
    assert!(capabilities.iter().any(|name| name == crate::daemon::protocol::PREDECESSOR_RETIRE_CAPABILITY));
    assert_eq!(retire::capability(false), None, "never offered beyond the local owner socket");
}

#[test]
fn runtime_version_reads_the_staged_generation_segment() {
    assert_eq!(
        retire::runtime_version(Path::new("/Users/x/Library/Application Support/Ferryx/daemon-runtime/2026.1212.1-3b23dc6/ferryx")),
        Some("2026.1212.1".to_owned()),
    );
    assert_eq!(retire::runtime_version(Path::new("/opt/daemon-runtime/2026.1213.1-rc1-abc/ferryx")), Some("2026.1213.1-rc1".to_owned()));
    assert_eq!(retire::runtime_version(Path::new("/Applications/Ferryx.app/Contents/MacOS/ferryx")), None);
    assert_eq!(retire::runtime_version(Path::new("/x/daemon-runtime/nohash/ferryx")), None);
}

#[test]
fn retire_wire_shape_is_camel_case() {
    let request: DaemonRequest = serde_json::from_value(serde_json::json!({
        "type": "retirePredecessor", "pid": 7, "start": 9, "confirmSessions": ["a"]
    })).unwrap();
    assert!(matches!(request, DaemonRequest::RetirePredecessor { pid: 7, start: 9, ref confirm_sessions } if confirm_sessions == &["a"]));
    let result = crate::daemon::protocol::RetireSessionResult {
        session_id: "a".into(), outcome: RetireSessionOutcome::Failed, code: Some(retire::RESTORE_FAILED.into()), details: None,
    };
    assert_eq!(
        serde_json::to_value(DaemonResponse::RetirePredecessorOk { results: vec![result] }).unwrap(),
        serde_json::json!({"type":"retirePredecessorOk","results":[{"sessionId":"a","outcome":"failed","code":"RESTORE_FAILED"}]}),
    );
}
