use super::*;
use std::io::BufRead as _;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ferryx_ptykeeper::protocol::{recv_frame, send_frame, Frame, Kind};

use ferryx_daemon::daemon::keeper_session::{OwnershipRecord, SessionOwner};

/// The real keeper binary: `$FERRYX_PTY_KEEPER_BIN`, else built from this checkout once per test
/// process. The keeper is another workspace, so `cargo test` of this crate does not build it, and
/// a binary left in some target directory may be missing or from older sources. A failed build is
/// a failure, never a skip.
fn keeper_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        if let Some(path) = std::env::var_os("FERRYX_PTY_KEEPER_BIN") {
            return PathBuf::from(path);
        }
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ferryx-ptykeeper");
        let output = Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "--message-format=json-render-diagnostics",
            ])
            .arg("--manifest-path")
            .arg(crate_dir.join("Cargo.toml"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo to build ferryx-ptykeeper");
        assert!(
            output.status.success(),
            "building ferryx-ptykeeper failed: {}",
            output.status
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["target"]["name"] == "ferryx-ptykeeper")
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no ferryx-ptykeeper executable")
    })
}

/// A real keeper process serving a private runtime directory, the way an installed keeper runs.
struct KeeperProcess {
    dir: tempfile::TempDir,
    child: Arc<Mutex<Child>>,
    pid: u32,
}

impl KeeperProcess {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("runtime dir");
        // The keeper refuses a socket whose parent group or other may write, as a real runtime
        // dir (0700) never is; tempdir's mode follows the umask, which is 002 on some hosts.
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("runtime dir 0700");
        let socket = KeeperClient::socket_path(dir.path());
        let mut child = Command::new(keeper_binary())
            .arg("--socket")
            .arg(&socket)
            .env("FERRYX_RUNTIME_DIR", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the keeper");
        // The keeper prints its listening line right after it bound the socket.
        let mut stderr = std::io::BufReader::new(child.stderr.take().expect("stderr"));
        let mut line = String::new();
        stderr
            .read_line(&mut line)
            .expect("the keeper's first line");
        assert!(
            line.contains("listening on"),
            "keeper did not start: {line}"
        );
        std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
        let pid = child.id();
        Self {
            dir,
            child: Arc::new(Mutex::new(child)),
            pid,
        }
    }

    fn store(&self) -> OwnershipStore {
        OwnershipStore::in_runtime_dir(self.dir.path())
    }

    /// Spawns `exec cat` on the keeper at epoch 1, as an earlier build did, and records it.
    fn spawn(&self, session_id: &str) -> KeeperSessionView {
        let mut client = KeeperClient::connect(self.dir.path()).expect("keeper client");
        let reply = client
            .spawn(
                session_id,
                &["/bin/sh".into(), "-c".into(), "exec cat".into()],
                &[],
                None,
                80,
                24,
                1,
            )
            .expect("the keeper spawns the shell");
        self.store()
            .record(OwnershipRecord {
                session_id: session_id.to_string(),
                owner: SessionOwner::Keeper,
                epoch: reply.epoch,
                cols: 80,
                rows: 24,
                pid: reply.pid,
                process_start_time: None,
                generation: Some("9.9.9".into()),
                created_at: 0,
                checkpoint_offset: 0,
                vault_principal: None,
            })
            .expect("record the keeper session");
        client
            .write(session_id, reply.epoch, b"before-adoption\n")
            .expect("write before adoption");
        KeeperSessionView {
            session_id: session_id.to_string(),
            pid: reply.pid,
            epoch: reply.epoch,
            sequence_offset: reply.sequence_offset,
            cols: 80,
            rows: 24,
            owner: "keeper".into(),
            generation: "9.9.9".into(),
        }
    }

    fn listed(&self) -> Vec<String> {
        KeeperClient::connect(self.dir.path())
            .and_then(|mut client| client.ownership())
            .expect("the keeper answers")
            .into_iter()
            .map(|entry| entry.session_id)
            .collect()
    }

    fn running(&self) -> bool {
        self.child.lock().unwrap().try_wait().unwrap().is_none()
    }
}

impl Drop for KeeperProcess {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Stands in for the keeper's launchd job: the job pid is the keeper process this test started,
/// and stopping it sends that process SIGTERM, which is what `launchctl bootout` does.
struct FakeJob {
    child: Arc<Mutex<Child>>,
    pid: Option<u32>,
    stops: AtomicUsize,
    hold: Option<(PathBuf, String)>,
    /// `stop` records the call but sends nothing, and the first `wait_gone` times out, so the
    /// keeper outlives the exit wait and the test decides when it dies.
    late_exit: bool,
    waits: AtomicUsize,
    retired: Mutex<Option<std::sync::mpsc::Sender<Vec<String>>>>,
    held: Mutex<Option<HandoffClient>>,
}

impl FakeJob {
    fn of(keeper: &KeeperProcess) -> Self {
        Self {
            child: Arc::clone(&keeper.child),
            pid: Some(keeper.pid),
            stops: AtomicUsize::new(0),
            hold: None,
            late_exit: false,
            waits: AtomicUsize::new(0),
            retired: Mutex::new(None),
            held: Mutex::new(None),
        }
    }
}

impl KeeperRetirement for FakeJob {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        Ok(self.pid)
    }

    fn stop(&self) -> Result<(), String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        if self.late_exit {
            return Ok(());
        }
        let pid = self.child.lock().unwrap().id();
        // SAFETY: the pid is this test's own child, which has not been reaped yet.
        (unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0)
            .then_some(())
            .ok_or_else(|| std::io::Error::last_os_error().to_string())
    }

    fn wait_gone(&self, _pid: u32) -> std::io::Result<bool> {
        if self.late_exit && self.waits.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(false);
        }
        Ok(self.child.lock().unwrap().wait().is_ok())
    }

    fn remove_generations(&self) -> Result<Vec<String>, String> {
        let removed = vec!["9.9.9".to_string()];
        if let Some(sender) = self.retired.lock().unwrap().take() {
            let _ = sender.send(removed.clone());
        }
        Ok(removed)
    }

    /// Takes the PTY first on a second connection, so the adoption's own `ACQUIRE_PTY` is
    /// refused as held.
    fn before_acquire(&self, session_id: &str, epoch: u64) {
        if let Some((socket, target)) = &self.hold {
            if target == session_id {
                let mut other = HandoffClient::connect(socket).expect("second connection");
                drop(other.acquire(session_id, epoch).expect("the PTY is free"));
                *self.held.lock().unwrap() = Some(other);
            }
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// A keeper whose exit can never be awaited and whose pid is reported alive for `alive_probes`
/// probes.
struct UnwaitableJob {
    alive_probes: usize,
    probes: AtomicUsize,
    waits: AtomicUsize,
}

impl KeeperRetirement for UnwaitableJob {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        Ok(None)
    }
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn wait_gone(&self, _pid: u32) -> std::io::Result<bool> {
        self.waits.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::from_raw_os_error(libc::EBADF))
    }
    fn pid_alive(&self, _pid: u32) -> bool {
        self.probes.fetch_add(1, Ordering::SeqCst) < self.alive_probes
    }
    fn remove_generations(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

/// An exit that cannot be awaited falls back to pid probes with a doubling, capped backoff
/// and ends once the pid is gone, instead of spinning on the failed wait.
#[test]
fn an_unwaitable_exit_is_probed_with_backoff_until_the_pid_is_gone() {
    let job = UnwaitableJob {
        alive_probes: 8,
        probes: AtomicUsize::new(0),
        waits: AtomicUsize::new(0),
    };
    let mut pauses = Vec::new();
    wait_until_gone(&job, 4242, |pause| pauses.push(pause));
    assert_eq!(job.probes.load(Ordering::SeqCst), 9);
    assert_eq!(job.waits.load(Ordering::SeqCst), 9);
    let ms: Vec<u128> = pauses.iter().map(Duration::as_millis).collect();
    assert_eq!(ms, vec![100, 200, 400, 800, 1600, 3200, 5000, 5000]);
}

/// The default probe treats only ESRCH as gone: this process is alive, a reaped child is not.
#[test]
fn the_default_pid_probe_reports_only_an_absent_pid_gone() {
    let job = RecordedJob::default();
    assert!(job.pid_alive(std::process::id()));
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(!job.pid_alive(pid));
}

/// Waits until the hub's history for `session_id` contains `needle`.
async fn hub_shows(service: &TerminalService, session_id: &str, needle: &[u8]) {
    let (history, mut rx) = service
        .output_hub()
        .subscribe(session_id)
        .expect("the adopted session has a hub");
    let mut seen = history;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !seen.windows(needle.len()).any(|window| window == needle) {
            match rx.recv().await {
                Ok(chunk) => seen.extend_from_slice(&chunk.bytes),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(error) => panic!("{session_id} stopped publishing: {error}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{session_id} never showed {:?}; saw {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&seen)
        )
    });
}

async fn run_adoption(
    service: &Arc<TerminalService>,
    runtime_dir: &Path,
    views: &[KeeperSessionView],
    store: OwnershipStore,
    job: Arc<FakeJob>,
) -> KeeperAdoption {
    let (service, runtime_dir, views) = (
        Arc::clone(service),
        runtime_dir.to_path_buf(),
        views.to_vec(),
    );
    tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || {
            let job: Arc<dyn KeeperRetirement + Send + Sync> = job;
            adopt_and_retire(&service, &runtime_dir, &views, &store, Some(job))
        }),
    )
    .await
    .expect("the adoption finishes")
    .unwrap()
    .expect("the keeper answers")
}

#[tokio::test(flavor = "multi_thread")]
async fn three_keeper_sessions_move_into_the_daemon_and_the_keeper_is_stopped() {
    let keeper = KeeperProcess::start();
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| keeper.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());
    let job = Arc::new(FakeJob::of(&keeper));

    let adoption = run_adoption(
        &service,
        keeper.dir.path(),
        &views,
        keeper.store(),
        Arc::clone(&job),
    )
    .await;

    assert_eq!(adoption.adopted, vec!["a", "b", "c"]);
    assert!(adoption.kept.is_empty(), "{adoption:?}");
    assert!(adoption.retired, "{adoption:?}");
    assert_eq!(adoption.keeper_pid, Some(keeper.pid));
    assert_eq!(adoption.partial_report(), None);
    assert_eq!(adoption.removed_generations, vec!["9.9.9"]);
    assert_eq!(job.stops.load(Ordering::SeqCst), 1);
    assert!(!keeper.running(), "the keeper process is gone");
    assert!(
        !KeeperClient::socket_path(keeper.dir.path()).exists(),
        "the stopped keeper's socket is removed"
    );
    for view in &views {
        assert!(pid_alive(view.pid), "{} lost its child", view.session_id);
        hub_shows(&service, &view.session_id, b"before-adoption").await;
        // Input now goes straight to the adopted master, and the child echoes it back.
        service
            .write_input(&view.session_id, b"after-adoption\n")
            .expect("write to the adopted session");
        hub_shows(&service, &view.session_id, b"after-adoption").await;
    }
    assert!(
        keeper.store().load().unwrap().keeper_owned().is_empty(),
        "adopted sessions leave no keeper ownership record"
    );
    for view in &views {
        service.close_session(&view.session_id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_refused_acquire_hands_every_pty_back_and_keeps_the_keeper() {
    let keeper = KeeperProcess::start();
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| keeper.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());
    let mut job = FakeJob::of(&keeper);
    job.hold = Some((KeeperClient::socket_path(keeper.dir.path()), "c".into()));
    let job = Arc::new(job);

    let adoption = run_adoption(
        &service,
        keeper.dir.path(),
        &views,
        keeper.store(),
        Arc::clone(&job),
    )
    .await;

    assert!(!adoption.retired);
    assert!(adoption.adopted.is_empty(), "{adoption:?}");
    assert_eq!(adoption.kept.len(), 3, "{adoption:?}");
    let report = adoption
        .partial_report()
        .expect("a partial adoption is reported");
    assert!(report.starts_with(KEEPER_ADOPT_PARTIAL), "{report}");
    assert!(report.contains("ACQUIRE_PTY"), "{report}");
    assert_eq!(
        job.stops.load(Ordering::SeqCst),
        0,
        "the job is never stopped"
    );
    assert!(keeper.running(), "the keeper stays alive");
    job.held
        .lock()
        .unwrap()
        .take()
        .expect("the second connection holds c")
        .release("c")
        .expect("hand c back");
    let mut listed = keeper.listed();
    listed.sort();
    assert_eq!(
        listed,
        vec!["a", "b", "c"],
        "the keeper still owns every session"
    );
    for view in &views {
        assert!(pid_alive(view.pid), "{} lost its child", view.session_id);
        assert!(
            service
                .pty_manager()
                .get_session(&view.session_id)
                .is_none(),
            "{} has no local copy left",
            view.session_id
        );
        // No connection holds the PTY any more, so it can be acquired again at the epoch the
        // adoption fenced, without a newer attach reclaiming it first.
        let mut handoff =
            HandoffClient::connect(&KeeperClient::socket_path(keeper.dir.path())).unwrap();
        handoff
            .acquire(&view.session_id, view.epoch + 1)
            .expect("the keeper holds the PTY again");
        handoff.release(&view.session_id).unwrap();
    }
    assert_eq!(keeper.store().load().unwrap().keeper_owned().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_keeper_is_stopped_without_an_acquire() {
    let keeper = KeeperProcess::start();
    let service = Arc::new(TerminalService::default());
    let job = Arc::new(FakeJob::of(&keeper));
    let adoption = run_adoption(
        &service,
        keeper.dir.path(),
        &[],
        keeper.store(),
        Arc::clone(&job),
    )
    .await;
    assert!(
        adoption.retired && adoption.adopted.is_empty(),
        "{adoption:?}"
    );
    assert!(!keeper.running());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keeper_that_exits_after_the_wait_leaves_every_session_with_the_daemon() {
    let keeper = KeeperProcess::start();
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| keeper.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());
    let (retired_tx, retired_rx) = std::sync::mpsc::channel();
    let mut job = FakeJob::of(&keeper);
    job.late_exit = true;
    *job.retired.lock().unwrap() = Some(retired_tx);
    let job = Arc::new(job);

    let adoption = run_adoption(
        &service,
        keeper.dir.path(),
        &views,
        keeper.store(),
        Arc::clone(&job),
    )
    .await;

    assert!(adoption.exit_pending && !adoption.retired, "{adoption:?}");
    assert_eq!(adoption.adopted, vec!["a", "b", "c"]);
    assert!(adoption.kept.is_empty(), "{adoption:?}");
    assert_eq!(adoption.partial_report(), None, "nothing is the keeper's");
    // The watcher is now blocked reaping the keeper with its handle locked, so the keeper is
    // probed and signalled by pid alone until the watcher reports.
    assert!(pid_alive(keeper.pid), "the keeper outlived the wait");

    // The keeper dies late, as a booted-out job whose SIGTERM landed after the wait does.
    // SAFETY: the pid is this test's own child; the watcher reaps it only after it exits.
    assert_eq!(unsafe { libc::kill(keeper.pid as i32, libc::SIGTERM) }, 0);
    let removed =
        tokio::task::spawn_blocking(move || retired_rx.recv_timeout(Duration::from_secs(30)))
            .await
            .unwrap()
            .expect("the watcher finishes the retirement once the keeper exits");
    assert_eq!(removed, vec!["9.9.9"]);
    assert!(!keeper.running());
    assert!(
        !KeeperClient::socket_path(keeper.dir.path()).exists(),
        "the exited keeper's socket is removed"
    );
    for view in &views {
        assert!(
            pid_alive(view.pid),
            "{} died with the keeper",
            view.session_id
        );
        service
            .write_input(&view.session_id, b"after-late-exit\n")
            .expect("write to the adopted session");
        hub_shows(&service, &view.session_id, b"after-late-exit").await;
    }
    assert!(
        keeper.store().load().unwrap().keeper_owned().is_empty(),
        "no session is recorded as the keeper's"
    );
    for view in &views {
        service.close_session(&view.session_id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_running_another_pid_keeps_the_keeper() {
    let keeper = KeeperProcess::start();
    let views = vec![keeper.spawn("a")];
    let service = Arc::new(TerminalService::default());
    let mut job = FakeJob::of(&keeper);
    job.pid = Some(1);
    let job = Arc::new(job);
    let adoption = run_adoption(
        &service,
        keeper.dir.path(),
        &views,
        keeper.store(),
        Arc::clone(&job),
    )
    .await;
    assert!(
        !adoption.retired && adoption.adopted.is_empty(),
        "{adoption:?}"
    );
    assert!(
        adoption.partial_report().unwrap().contains("runs pid 1"),
        "{adoption:?}"
    );
    assert_eq!(job.stops.load(Ordering::SeqCst), 0);
    assert!(keeper.running());
}

/// A keeper that answers `HELLO` with the given capabilities and nothing else, as a keeper that
/// predates `fd-handoff-v1` does for this pass.
fn hello_only_keeper(capabilities: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(KeeperClient::socket_path(dir.path())).unwrap();
    let capabilities: Vec<String> = capabilities.iter().map(|c| c.to_string()).collect();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let capabilities = capabilities.clone();
            std::thread::spawn(move || {
                use std::os::fd::AsRawFd as _;
                while let Ok(frame) = recv_frame(stream.as_raw_fd()) {
                    if frame.kind != Kind::Hello {
                        return;
                    }
                    let ack = Frame::new(
                        Kind::HelloAck,
                        frame.request_id.clone(),
                        frame.frame_sequence,
                        serde_json::json!({
                            "protocolMajor": ferryx_ptykeeper::PROTOCOL_MAJOR,
                            "protocolMinor": 0,
                            "pid": std::process::id(),
                            "capabilities": capabilities,
                        }),
                    );
                    if send_frame(stream.as_raw_fd(), &ack).is_err() {
                        return;
                    }
                }
            });
        }
    });
    dir
}

/// Records the retirement calls for a keeper this test does not run as a process.
#[derive(Default)]
struct RecordedJob {
    stops: AtomicUsize,
}

impl KeeperRetirement for RecordedJob {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        Ok(Some(std::process::id()))
    }
    fn stop(&self) -> Result<(), String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn wait_gone(&self, _pid: u32) -> std::io::Result<bool> {
        Ok(true)
    }
    fn remove_generations(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

fn view(session_id: &str) -> KeeperSessionView {
    KeeperSessionView {
        session_id: session_id.into(),
        pid: 4242,
        epoch: 1,
        sequence_offset: 0,
        cols: 80,
        rows: 24,
        owner: "keeper".into(),
        generation: "2026.1203.1".into(),
    }
}

#[test]
fn a_keeper_without_fd_handoff_keeps_its_sessions_and_is_not_stopped() {
    let dir = hello_only_keeper(&["epoch-fenced-checkpoint-v1"]);
    let service = TerminalService::default();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    let job = Arc::new(RecordedJob::default());
    let retirement: Arc<dyn KeeperRetirement + Send + Sync> = job.clone();
    let adoption = adopt_and_retire(
        &service,
        dir.path(),
        &[view("old")],
        &store,
        Some(retirement),
    )
    .unwrap();
    assert!(!adoption.retired);
    assert_eq!(adoption.kept.len(), 1);
    assert!(
        adoption
            .partial_report()
            .unwrap()
            .contains(ferryx_ptykeeper::CAPABILITY_FD_HANDOFF),
        "{adoption:?}"
    );
    assert_eq!(job.stops.load(Ordering::SeqCst), 0);
}

#[test]
fn an_empty_keeper_without_fd_handoff_is_still_stopped() {
    let dir = hello_only_keeper(&[]);
    let service = TerminalService::default();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    let job = Arc::new(RecordedJob::default());
    let retirement: Arc<dyn KeeperRetirement + Send + Sync> = job.clone();
    let adoption =
        adopt_and_retire(&service, dir.path(), &[], &store, Some(retirement)).unwrap();
    assert!(adoption.retired, "{adoption:?}");
    assert_eq!(job.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn a_runtime_that_may_not_stop_the_job_moves_nothing() {
    let dir = hello_only_keeper(&[ferryx_ptykeeper::CAPABILITY_FD_HANDOFF]);
    let service = TerminalService::default();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    let adoption = adopt_and_retire(&service, dir.path(), &[view("a")], &store, None).unwrap();
    assert!(
        !adoption.retired && adoption.kept.len() == 1,
        "{adoption:?}"
    );
}

#[test]
fn no_keeper_socket_is_an_error_not_an_empty_adoption() {
    let dir = tempfile::tempdir().unwrap();
    let service = TerminalService::default();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    let error =
        adopt_and_retire(&service, dir.path(), &[], &store, None).expect_err("nothing answers");
    assert!(
        error.contains("keeper handoff connection failed"),
        "{error}"
    );
}
