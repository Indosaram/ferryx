//! Keeper adoption against a real keeper process run by real launchd, under a private label.
//!
//! The keeper is the binary built from `crates/ferryx-ptykeeper` (the source shipped as
//! v2026.1216.2), bootstrapped as a LaunchAgent with the same plist generator the shipped keeper
//! job used, plus this run's isolated runtime. The adoption itself is the daemon's own
//! `keeper_adopt::adopt_and_retire` with the production `LaunchdKeeperJob`.
//!
//! The cases need a Darwin GUI session, so they are `#[ignore]`d and asked for with
//! `FERRYX_REAL_LAUNCHD_SUPERVISOR=1`, exactly like the supervisor's real-launchd acceptance. Asked,
//! every prerequisite must hold; a missing one fails. Only labels this run minted are bootstrapped or
//! booted out; the shipped labels are refused by `is_private_label` before any `launchctl` call.

#![cfg(target_os = "macos")]

#[path = "support/hermetic_home.rs"]
mod hermetic_home;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use ferryx_lib::daemon::keeper_adopt::{
    adopt_and_retire, KeeperAdoption, KeeperRetirement, KEEPER_ADOPT_PARTIAL,
};
use ferryx_lib::daemon::keeper_client::KeeperClient;
use ferryx_lib::daemon::keeper_launchd::{
    generate_keeper_launchd_plist, is_private_label, LaunchdKeeperJob,
};
use ferryx_lib::daemon::keeper_session::{
    KeeperSessionView, OwnershipRecord, OwnershipStore, SessionOwner,
};
use ferryx_lib::daemon::launchd::with_job_environment;
use ferryx_lib::terminal::TerminalService;
use ferryx_ptykeeper::handoff::HandoffClient;
use notify::Watcher as _;

const ASK_ENV: &str = "FERRYX_REAL_LAUNCHD_SUPERVISOR";
const LABEL_PREFIX: &str = "com.ferryx.qa.keeper-adopt";
const WAIT: Duration = Duration::from_secs(60);

fn require_real_launchd() -> PathBuf {
    assert!(
        std::env::var(ASK_ENV).is_ok_and(|value| !value.trim().is_empty()),
        "these cases are asked for with {ASK_ENV}=1; unasked they must stay ignored"
    );
    let explicit = std::env::var_os("FERRYX_PTY_KEEPER_BIN").map(PathBuf::from);
    let built = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/ferryx-ptykeeper/target/debug/ferryx-ptykeeper");
    let keeper = explicit.unwrap_or(built);
    assert!(
        keeper.is_file(),
        "{ASK_ENV} is set but {} is missing; build it with `cargo build --manifest-path \
         crates/ferryx-ptykeeper/Cargo.toml`",
        keeper.display()
    );
    launchctl(&["print", &domain()]).unwrap_or_else(|error| {
        panic!(
            "{ASK_ENV} is set but {} is not reachable: {error}",
            domain()
        )
    });
    keeper.canonicalize().unwrap()
}

fn domain() -> String {
    // SAFETY: `getuid` takes no arguments and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("/bin/launchctl")
        .args(args)
        .output()
        .map_err(|error| format!("launchctl {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "launchctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 is an existence probe and sends nothing.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// One run: a private tree, a private label, and a keeper job launchd runs from that tree.
struct Lab {
    root: tempfile::TempDir,
    label: String,
    plist: PathBuf,
}

impl Lab {
    fn start(keeper: &Path, role: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix("fx-ka-")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["runtime", "LaunchAgents", "logs", "keeper/2026.1216.2"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            root.path().join("runtime"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::copy(
            keeper,
            root.path().join("keeper/2026.1216.2/ferryx-ptykeeper"),
        )
        .unwrap();
        let token = root
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_lowercase();
        let label = format!("{LABEL_PREFIX}.{role}.{token}");
        assert!(is_private_label(&label), "{label} must be private");
        let plist = root
            .path()
            .join("LaunchAgents")
            .join(format!("{label}.plist"));
        let content = with_job_environment(
            generate_keeper_launchd_plist(
                &label,
                &root
                    .path()
                    .join("keeper/2026.1216.2/ferryx-ptykeeper")
                    .to_string_lossy(),
                &root.path().join("logs"),
                true,
            ),
            &[(
                "FERRYX_RUNTIME_DIR".to_string(),
                root.path().join("runtime").to_string_lossy().into_owned(),
            )],
        );
        std::fs::write(&plist, content).unwrap();
        let lab = Self { root, label, plist };
        let socket = KeeperClient::socket_path(&lab.runtime());
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        watcher
            .watch(&lab.runtime(), notify::RecursiveMode::NonRecursive)
            .unwrap();
        launchctl(&["bootstrap", &domain(), &lab.plist.to_string_lossy()]).unwrap();
        // The socket appearing is the keeper's readiness; each directory event re-checks it.
        while KeeperClient::connect(&lab.runtime()).is_err() {
            rx.recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("the keeper job never bound {}", socket.display()));
        }
        lab
    }

    fn runtime(&self) -> PathBuf {
        self.root.path().join("runtime")
    }

    fn store(&self) -> OwnershipStore {
        OwnershipStore::in_runtime_dir(self.runtime())
    }

    fn job(&self) -> LaunchdKeeperJob {
        LaunchdKeeperJob::new(
            self.label.clone(),
            self.plist.clone(),
            self.root.path().join("keeper"),
        )
    }

    fn job_pid(&self) -> Option<u32> {
        self.job().job_pid().unwrap()
    }

    fn registered(&self) -> bool {
        launchctl(&["print", &format!("{}/{}", domain(), self.label)]).is_ok()
    }

    fn spawn(&self, session_id: &str) -> KeeperSessionView {
        let mut client = KeeperClient::connect(&self.runtime()).unwrap();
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
            .unwrap();
        self.store()
            .record(OwnershipRecord {
                session_id: session_id.to_string(),
                owner: SessionOwner::Keeper,
                epoch: reply.epoch,
                cols: 80,
                rows: 24,
                pid: reply.pid,
                process_start_time: None,
                generation: Some("2026.1216.2".into()),
                created_at: 0,
                checkpoint_offset: 0,
                vault_principal: None,
            })
            .unwrap();
        client
            .write(session_id, reply.epoch, b"before-adoption\n")
            .unwrap();
        KeeperSessionView {
            session_id: session_id.to_string(),
            pid: reply.pid,
            epoch: reply.epoch,
            sequence_offset: reply.sequence_offset,
            cols: 80,
            rows: 24,
            owner: "keeper".into(),
            generation: "2026.1216.2".into(),
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // Children the keeper still owns are this run's `cat`s; end them before the job goes.
        if let Ok(mut client) = KeeperClient::connect(&self.runtime()) {
            if let Ok(entries) = client.ownership() {
                for entry in entries {
                    if entry.pid > 1 {
                        // SAFETY: the pid is a child this run spawned on its own keeper.
                        unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGKILL) };
                    }
                }
            }
        }
        let _ = launchctl(&["bootout", &format!("{}/{}", domain(), self.label)]);
    }
}

/// Wraps the production job so one session's PTY is taken by another connection first, which makes
/// that session's `ACQUIRE_PTY` fail exactly as a held PTY does.
struct HoldOne {
    job: LaunchdKeeperJob,
    socket: PathBuf,
    target: String,
    held: std::sync::Mutex<Option<HandoffClient>>,
}

impl KeeperRetirement for HoldOne {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        self.job.job_pid()
    }
    fn stop(&self) -> Result<(), String> {
        self.job.stop()
    }
    fn wait_gone(&self, pid: u32) -> std::io::Result<bool> {
        self.job.wait_gone(pid)
    }
    fn remove_generations(&self) -> Result<Vec<String>, String> {
        self.job.remove_generations()
    }
    fn before_acquire(&self, session_id: &str, epoch: u64) {
        if session_id == self.target {
            let mut other = HandoffClient::connect(&self.socket).unwrap();
            drop(other.acquire(session_id, epoch).unwrap());
            *self.held.lock().unwrap() = Some(other);
        }
    }
}

/// Wraps the production job so its first exit wait reports a timeout, as a keeper that dies only
/// after the bounded wait does, and reports when the retirement finally finishes.
struct LateWait {
    job: LaunchdKeeperJob,
    waits: std::sync::atomic::AtomicUsize,
    finished: std::sync::Mutex<Option<mpsc::Sender<Vec<String>>>>,
}

impl KeeperRetirement for LateWait {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        self.job.job_pid()
    }
    fn stop(&self) -> Result<(), String> {
        self.job.stop()
    }
    fn wait_gone(&self, pid: u32) -> std::io::Result<bool> {
        if self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Ok(false);
        }
        self.job.wait_gone(pid)
    }
    fn remove_generations(&self) -> Result<Vec<String>, String> {
        let removed = self.job.remove_generations();
        if let (Ok(versions), Some(sender)) = (&removed, self.finished.lock().unwrap().take()) {
            let _ = sender.send(versions.clone());
        }
        removed
    }
}

async fn adopt(
    service: &Arc<TerminalService>,
    lab: &Lab,
    views: &[KeeperSessionView],
    retirement: Arc<dyn KeeperRetirement + Send + Sync>,
) -> KeeperAdoption {
    let (service, runtime, views, store) = (
        Arc::clone(service),
        lab.runtime(),
        views.to_vec(),
        lab.store(),
    );
    tokio::time::timeout(
        WAIT,
        tokio::task::spawn_blocking(move || {
            adopt_and_retire(&service, &runtime, &views, &store, Some(retirement))
        }),
    )
    .await
    .expect("the adoption finishes")
    .unwrap()
    .expect("the keeper answers")
}

async fn hub_shows(service: &TerminalService, session_id: &str, needle: &[u8]) {
    let (history, mut rx) = service.output_hub().subscribe(session_id).unwrap();
    let mut seen = history;
    tokio::time::timeout(WAIT, async {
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

#[ignore = "needs a real Darwin launchd GUI session; set FERRYX_REAL_LAUNCHD_SUPERVISOR=1"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launchd_keeper_with_three_sessions_is_adopted_and_booted_out() {
    let keeper = require_real_launchd();
    let lab = Lab::start(&keeper, "happy");
    let keeper_pid = lab.job_pid().expect("launchd runs the keeper");
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| lab.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());

    let adoption = adopt(&service, &lab, &views, Arc::new(lab.job())).await;

    assert!(adoption.retired, "{adoption:?}");
    assert_eq!(adoption.adopted, vec!["a", "b", "c"]);
    assert_eq!(adoption.keeper_pid, Some(keeper_pid));
    assert_eq!(adoption.removed_generations, vec!["2026.1216.2"]);
    assert!(!pid_alive(keeper_pid), "the keeper pid is gone");
    assert!(!lab.plist.exists(), "the keeper plist is gone");
    assert!(
        !lab.registered(),
        "launchd no longer has the job, so it cannot relaunch it"
    );
    assert!(
        KeeperClient::connect(&lab.runtime()).is_err(),
        "nothing serves the keeper socket"
    );
    for view in &views {
        assert!(pid_alive(view.pid), "{} lost its child", view.session_id);
        hub_shows(&service, &view.session_id, b"before-adoption").await;
        service
            .write_input(&view.session_id, b"after-adoption\n")
            .unwrap();
        hub_shows(&service, &view.session_id, b"after-adoption").await;
    }
    for view in &views {
        service.close_session(&view.session_id).await.unwrap();
    }
}

#[ignore = "needs a real Darwin launchd GUI session; set FERRYX_REAL_LAUNCHD_SUPERVISOR=1"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launchd_keeper_that_outlives_the_exit_wait_leaves_every_session_with_the_daemon() {
    let keeper = require_real_launchd();
    let lab = Lab::start(&keeper, "late");
    let keeper_pid = lab.job_pid().expect("launchd runs the keeper");
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| lab.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());
    let (finished_tx, finished_rx) = mpsc::channel();
    let late = Arc::new(LateWait {
        job: lab.job(),
        waits: std::sync::atomic::AtomicUsize::new(0),
        finished: std::sync::Mutex::new(Some(finished_tx)),
    });

    let adoption = adopt(&service, &lab, &views, late).await;

    assert!(adoption.exit_pending && !adoption.retired, "{adoption:?}");
    assert_eq!(adoption.adopted, vec!["a", "b", "c"]);
    assert!(adoption.kept.is_empty(), "{adoption:?}");
    assert!(!lab.plist.exists(), "the plist stays deleted");
    assert!(!lab.registered(), "the job stays unloaded");
    let removed = tokio::task::spawn_blocking(move || finished_rx.recv_timeout(WAIT))
        .await
        .unwrap()
        .expect("the watcher finishes the retirement once the keeper exits");
    assert_eq!(removed, vec!["2026.1216.2"]);
    assert!(!pid_alive(keeper_pid), "the keeper pid is gone");
    for view in &views {
        assert!(
            pid_alive(view.pid),
            "{} died with the keeper",
            view.session_id
        );
        service
            .write_input(&view.session_id, b"after-late-exit\n")
            .unwrap();
        hub_shows(&service, &view.session_id, b"after-late-exit").await;
    }
    for view in &views {
        service.close_session(&view.session_id).await.unwrap();
    }
}

#[ignore = "needs a real Darwin launchd GUI session; set FERRYX_REAL_LAUNCHD_SUPERVISOR=1"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_acquire_leaves_the_launchd_keeper_running_with_every_session() {
    let keeper = require_real_launchd();
    let lab = Lab::start(&keeper, "partial");
    let keeper_pid = lab.job_pid().expect("launchd runs the keeper");
    let views: Vec<_> = ["a", "b", "c"].iter().map(|id| lab.spawn(id)).collect();
    let service = Arc::new(TerminalService::default());
    let hold = Arc::new(HoldOne {
        job: lab.job(),
        socket: KeeperClient::socket_path(&lab.runtime()),
        target: "b".into(),
        held: std::sync::Mutex::new(None),
    });

    let adoption = adopt(&service, &lab, &views, hold.clone()).await;

    assert!(!adoption.retired, "{adoption:?}");
    assert!(adoption.adopted.is_empty(), "{adoption:?}");
    let report = adoption.partial_report().unwrap();
    assert!(report.starts_with(KEEPER_ADOPT_PARTIAL), "{report}");
    assert_eq!(
        lab.job_pid(),
        Some(keeper_pid),
        "the same keeper is still running"
    );
    assert!(lab.plist.exists(), "the plist stays");
    assert!(lab.root.path().join("keeper/2026.1216.2").is_dir());
    hold.held
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .release("b")
        .unwrap();
    let mut listed: Vec<String> = KeeperClient::connect(&lab.runtime())
        .unwrap()
        .ownership()
        .unwrap()
        .into_iter()
        .map(|entry| entry.session_id)
        .collect();
    listed.sort();
    assert_eq!(listed, vec!["a", "b", "c"]);
    for view in &views {
        assert!(pid_alive(view.pid), "{} lost its child", view.session_id);
        assert!(service
            .pty_manager()
            .get_session(&view.session_id)
            .is_none());
    }
}
