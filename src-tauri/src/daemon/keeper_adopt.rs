//! Moves every PTY a keeper still owns into this daemon, then stops the keeper for good.
//!
//! The keeper only ever served sessions an earlier build spawned on it; this daemon opens every new
//! master itself. So on start, a keeper that answers its socket is drained: each session is fenced
//! with a newer epoch, its master crosses the keeper's `ACQUIRE_PTY` SCM_RIGHTS reply, the bytes the
//! keeper already logged are published into this daemon's hub, and the master is adopted as a local
//! PTY session with its own reader. Every acquire runs on one handoff connection that stays open,
//! because closing it is what hands a PTY back to the keeper.
//!
//! Keepers already installed (every shipped generation) have no verb that forgets a session without
//! signalling its child, and their `SHUTDOWN` kills the children. So once this daemon holds every
//! PTY, the keeper owns nothing this daemon failed to adopt, and its launchd job is removed instead:
//! the plist is deleted, `launchctl bootout` stops the job (SIGTERM; the keeper has no handler, so it
//! exits without touching its children, which run in their own sessions), and this daemon waits for
//! the keeper pid to exit. Only then is the handoff connection dropped, the stale socket removed and
//! the keeper generations deleted.
//!
//! Any failure before the bootout leaves the keeper exactly as it was: every acquired PTY is handed
//! back with `RELEASE_PTY`, every local adoption is undone without sending the child EOF, and the
//! result names [`KEEPER_ADOPT_PARTIAL`].
//!
//! Once the bootout has run, nothing is ever handed back. The keeper has been signalled and may die
//! at any moment, and a PTY it holds alone dies with it. So when its pid has not exited within the
//! wait, this daemon keeps every adopted session and the handoff connection (which keeps the keeper
//! off those PTYs while it lives), leaves the job unloaded, and a watcher thread finishes the
//! retirement when the pid exits. Every ordering leaves each PTY with a holder: the keeper dying
//! late, the daemon dying first (closing the connection hands the PTYs back to a live keeper), or
//! the keeper never exiting.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferryx_ptykeeper::handoff::{DirectPty, HandoffClient};

use crate::daemon::keeper_client::KeeperClient;
use crate::daemon::keeper_session::{KeeperSessionView, OwnershipStore};
use crate::terminal::{PtySessionSnapshot, PtySessionState, TerminalService};

/// Reported when the keeper keeps its sessions and stays running.
pub const KEEPER_ADOPT_PARTIAL: &str = "KEEPER_ADOPT_PARTIAL";

/// The OS side of stopping a keeper: its service job and its files. The production implementation
/// is the keeper's launchd job (`keeper_launchd::LaunchdKeeperJob`); tests supply their own.
pub trait KeeperRetirement {
    /// The pid the service manager runs this keeper's job as. `Ok(None)` when the job is not running.
    fn job_pid(&self) -> Result<Option<u32>, String>;
    /// Stops the job so it is neither relaunched now nor loaded at the next login. On `Err` the job
    /// must be left as it was found.
    fn stop(&self) -> Result<(), String>;
    /// Waits, bounded, for `pid` to exit: `Ok(true)` once it has, `Ok(false)` when the wait ran
    /// out, `Err` when this platform could not wait on `pid` at all.
    fn wait_gone(&self, pid: u32) -> std::io::Result<bool>;
    /// Whether `pid` still names a process; the fallback when [`Self::wait_gone`] cannot wait.
    /// Only ESRCH from `kill(pid, 0)` counts as gone, so a process this daemon may not signal
    /// stays alive.
    fn pid_alive(&self, pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return true;
        };
        // SAFETY: signal 0 performs only the existence and permission check; nothing is sent.
        (unsafe { libc::kill(pid, 0) == 0 })
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    /// Deletes the keeper's installed generations, returning the versions removed. Called only once
    /// the keeper process is gone.
    fn remove_generations(&self) -> Result<Vec<String>, String>;
    /// Called after a session was fenced at `epoch` and before its `ACQUIRE_PTY`. Production does
    /// nothing here; a test uses it to make one acquire fail deterministically.
    fn before_acquire(&self, _session_id: &str, _epoch: u64) {}
}

/// What one adoption pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperAdoption {
    /// The keeper's pid, as its handshake reported it.
    pub keeper_pid: Option<u32>,
    /// Sessions this daemon now owns as local PTY sessions, in discovery order.
    pub adopted: Vec<String>,
    /// Sessions the keeper still owns, each with the reason.
    pub kept: Vec<(String, String)>,
    /// Whether the keeper process was stopped and is gone.
    pub retired: bool,
    /// The keeper job was booted out and every session moved, but its pid had not exited within the
    /// wait. A watcher thread holds the handoff connection until it does, then finishes the
    /// retirement; no session is the keeper's.
    pub exit_pending: bool,
    /// Why the keeper was not retired, when it was not.
    pub retire_refusal: Option<String>,
    /// Keeper generations deleted after it exited.
    pub removed_generations: Vec<String>,
}

impl KeeperAdoption {
    /// The [`KEEPER_ADOPT_PARTIAL`] line for a keeper that stays running, or `None` once it retired.
    pub fn partial_report(&self) -> Option<String> {
        if self.retired || self.exit_pending {
            return None;
        }
        let kept: Vec<String> = self
            .kept
            .iter()
            .map(|(session_id, reason)| format!("{session_id}: {reason}"))
            .collect();
        Some(format!(
            "{KEEPER_ADOPT_PARTIAL}: the keeper (pid {}) still owns {} session(s) and stays \
             running{}{}",
            self.keeper_pid
                .map_or_else(|| "unknown".to_string(), |pid| pid.to_string()),
            self.kept.len(),
            if kept.is_empty() {
                String::new()
            } else {
                format!(" [{}]", kept.join("; "))
            },
            self.retire_refusal
                .as_deref()
                .map(|why| format!("; {why}"))
                .unwrap_or_default(),
        ))
    }

    fn keep_all(&mut self, sessions: &[KeeperSessionView], reason: String) {
        self.adopted.clear();
        self.kept = sessions
            .iter()
            .map(|view| (view.session_id.clone(), reason.clone()))
            .collect();
        self.retire_refusal = Some(reason);
    }
}

/// Adopts every discovered keeper session into `service`, then stops the keeper through
/// `retirement`. With `retirement` absent (a runtime that may not touch the keeper's job) nothing is
/// acquired and the keeper keeps every session.
///
/// Must run on a blocking thread of a Tokio runtime: an adopted PTY's reader is a Tokio task, and
/// undoing an adoption awaits that reader. `Err` means no keeper connection could be opened, so every
/// session is still the keeper's.
pub fn adopt_and_retire(
    service: &TerminalService,
    runtime_dir: &Path,
    sessions: &[KeeperSessionView],
    store: &OwnershipStore,
    retirement: Option<Arc<dyn KeeperRetirement + Send + Sync>>,
) -> Result<KeeperAdoption, String> {
    let socket = KeeperClient::socket_path(runtime_dir);
    let mut handoff = HandoffClient::connect(&socket)
        .map_err(|error| format!("keeper handoff connection failed: {error}"))?;
    let mut adoption = KeeperAdoption {
        keeper_pid: handoff.keeper_pid(),
        ..KeeperAdoption::default()
    };
    let Some(retirement) = retirement else {
        adoption.keep_all(
            sessions,
            "this runtime may not stop the keeper's job, so no PTY is moved".into(),
        );
        return Ok(adoption);
    };
    if !sessions.is_empty() && !handoff.supports_handoff() {
        adoption.keep_all(
            sessions,
            format!(
                "the keeper does not serve {}, so its PTYs cannot move",
                ferryx_ptykeeper::CAPABILITY_FD_HANDOFF
            ),
        );
        return Ok(adoption);
    }
    // The pid the job runs, the pid the keeper names and the pid the kernel reports for this
    // connection must be one process before anything is acquired or stopped. While this connection
    // stays open that process cannot be replaced, so the check holds until the bootout.
    let keeper_pid = match verified_keeper_pid(&handoff, retirement.as_ref()) {
        Ok(pid) => pid,
        Err(reason) => {
            adoption.keep_all(sessions, reason);
            return Ok(adoption);
        }
    };

    if !sessions.is_empty() {
        let mut fence = match KeeperClient::connect(runtime_dir) {
            Ok(fence) => fence,
            Err(error) => {
                adoption.keep_all(sessions, format!("keeper connection failed: {error}"));
                return Ok(adoption);
            }
        };
        for view in sessions {
            match adopt_one(
                service,
                &mut fence,
                &mut handoff,
                keeper_pid,
                view,
                store,
                retirement.as_ref(),
            ) {
                Ok(()) => adoption.adopted.push(view.session_id.clone()),
                Err(reason) => {
                    tracing::warn!(
                        session_id = %view.session_id,
                        %reason,
                        "keeper session could not be adopted; every session stays with the keeper"
                    );
                    let failed = view.session_id.clone();
                    give_all_back(service, &mut handoff, &adoption.adopted);
                    adoption.keep_all(sessions, format!("{failed} was not adopted: {reason}"));
                    return Ok(adoption);
                }
            }
        }
    }

    if let Err(reason) = retirement.stop() {
        give_all_back(service, &mut handoff, &adoption.adopted);
        adoption.keep_all(
            sessions,
            format!("stopping the keeper job failed: {reason}"),
        );
        return Ok(adoption);
    }
    // From here on every PTY stays with this daemon: the keeper was signalled, so handing one back
    // would leave it with a process that may die at any moment.
    for session_id in &adoption.adopted {
        if let Err(error) = store.forget(session_id) {
            tracing::warn!(
                session_id,
                %error,
                "an adopted session's keeper ownership record could not be dropped"
            );
        }
    }
    match retirement.wait_gone(keeper_pid) {
        Ok(true) => {
            adoption.retired = true;
            adoption.removed_generations = finish_retirement(handoff, &socket, retirement.as_ref());
            return Ok(adoption);
        }
        Ok(false) => {}
        Err(error) => tracing::warn!(
            keeper_pid,
            %error,
            "the booted-out keeper's exit cannot be awaited; probing its pid instead"
        ),
    }
    tracing::warn!(
        keeper_pid,
        adopted = adoption.adopted.len(),
        "the booted-out keeper has not exited; this daemon keeps every session and holds the \
         handoff connection until it does"
    );
    adoption.exit_pending = true;
    let spawned = std::thread::Builder::new()
        .name("keeper-exit-watch".into())
        .spawn(move || watch_keeper_exit(handoff, socket, retirement, keeper_pid));
    if let Err(error) = spawned {
        // The connection closed with the closure. Every master is still open in this daemon, so
        // the sessions live on whenever the keeper exits; only the socket and generation cleanup is
        // left for the next start.
        tracing::warn!(%error, "the keeper exit watcher could not start");
    }
    Ok(adoption)
}

/// Holds the handoff connection until the booted-out keeper `pid` exits, then finishes its
/// retirement. Each wait is bounded; a keeper that never exits keeps this thread waiting, which is
/// the price of never handing a PTY back to a process that was told to die.
fn watch_keeper_exit(
    handoff: HandoffClient,
    socket: PathBuf,
    retirement: Arc<dyn KeeperRetirement + Send + Sync>,
    pid: u32,
) {
    wait_until_gone(retirement.as_ref(), pid, std::thread::sleep);
    let removed = finish_retirement(handoff, &socket, retirement.as_ref());
    tracing::info!(
        pid,
        removed = removed.len(),
        "the booted-out keeper exited; its retirement finished"
    );
}

/// First and longest pause between pid probes when the keeper's exit cannot be awaited.
const EXIT_PROBE_BACKOFF_MIN: std::time::Duration = std::time::Duration::from_millis(100);
const EXIT_PROBE_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// Returns once `pid` has exited. Each `wait_gone` is bounded, so a running keeper is waited on
/// without spinning; when the exit cannot be awaited at all, `pid` is probed with
/// `pid_alive`, pausing through `pause` with a doubling backoff capped at
/// [`EXIT_PROBE_BACKOFF_MAX`]. Nothing is handed back while it waits: the PTYs stay here.
fn wait_until_gone(
    retirement: &(dyn KeeperRetirement + Send + Sync),
    pid: u32,
    mut pause: impl FnMut(std::time::Duration),
) {
    let mut backoff = EXIT_PROBE_BACKOFF_MIN;
    let mut warned = false;
    loop {
        match retirement.wait_gone(pid) {
            Ok(true) => return,
            Ok(false) => backoff = EXIT_PROBE_BACKOFF_MIN,
            Err(error) => {
                if !warned {
                    warned = true;
                    tracing::warn!(
                        pid,
                        %error,
                        "the keeper's exit cannot be awaited; probing its pid with backoff"
                    );
                }
                if !retirement.pid_alive(pid) {
                    return;
                }
                pause(backoff);
                backoff = (backoff * 2).min(EXIT_PROBE_BACKOFF_MAX);
            }
        }
    }
}

/// Runs once the keeper pid has exited: drops the connection, removes the stale socket and the
/// keeper generations, and returns the versions removed.
fn finish_retirement(
    handoff: HandoffClient,
    socket: &Path,
    retirement: &dyn KeeperRetirement,
) -> Vec<String> {
    drop(handoff);
    remove_stale_socket(socket);
    retirement.remove_generations().unwrap_or_else(|error| {
        tracing::warn!(
            %error,
            "the retired keeper's generations could not all be removed"
        );
        Vec::new()
    })
}

fn verified_keeper_pid(
    handoff: &HandoffClient,
    retirement: &dyn KeeperRetirement,
) -> Result<u32, String> {
    let named = handoff
        .keeper_pid()
        .ok_or("the keeper's handshake names no pid")?;
    let peer = handoff
        .peer_pid()
        .ok_or("the kernel reports no pid for the keeper connection")?;
    if named != peer {
        return Err(format!(
            "the keeper names pid {named} but its connection belongs to pid {peer}"
        ));
    }
    match retirement.job_pid() {
        Ok(Some(job)) if job == named => Ok(named),
        Ok(Some(job)) => Err(format!(
            "the keeper job runs pid {job}, not the keeper's pid {named}"
        )),
        Ok(None) => Err(format!(
            "no keeper job runs the keeper's pid {named}, so stopping it cannot be proven"
        )),
        Err(error) => Err(format!("the keeper job could not be read: {error}")),
    }
}

/// Moves one session's PTY into `service`. On `Err` the keeper still owns the session.
fn adopt_one(
    service: &TerminalService,
    fence: &mut KeeperClient,
    handoff: &mut HandoffClient,
    keeper_pid: u32,
    view: &KeeperSessionView,
    store: &OwnershipStore,
    retirement: &dyn KeeperRetirement,
) -> Result<(), String> {
    let session_id = view.session_id.as_str();
    // A newer epoch fences any reader or writer an earlier daemon generation still holds, so no one
    // else can act on the session while it moves.
    let epoch = view.epoch.saturating_add(1);
    fence
        .attach_recovering(session_id, epoch, view.sequence_offset)
        .map_err(|error| format!("fencing epoch {epoch}: {error}"))?;
    retirement.before_acquire(session_id, epoch);
    let pty = handoff
        .acquire(session_id, epoch)
        .map_err(|error| format!("ACQUIRE_PTY: {error}"))?;
    let (tail, starts_midstream) =
        match read_tail(&pty, service.output_hub().session_ring_capacity()) {
            Ok(tail) => tail,
            Err(reason) => return Err(give_back(handoff, session_id, reason)),
        };
    let snapshot = PtySessionSnapshot {
        session_id: session_id.to_string(),
        incarnation: Some(format!("keeper:{keeper_pid}:{}:{epoch}", view.pid)),
        pid: Some(view.pid),
        // The keeper starts every child with `setsid`, so its process group is its pid.
        pgid: Some(view.pid),
        cols: view.cols,
        rows: view.rows,
        worktree_path: None,
        state: PtySessionState::Running,
        hub_snapshot: None,
        suspension_receipt: None,
        vault_principal: store.vault_principal(session_id),
    };
    let manager = service.pty_manager();
    if let Err(error) = manager.expect_transferred_owner(snapshot.clone()) {
        return Err(give_back(handoff, session_id, error.to_string()));
    }
    let output = match manager.adopt_transferred_session(pty.into_master(), snapshot) {
        Ok(output) => output,
        Err(error) => {
            manager.forget_transferred_owner(session_id);
            return Err(give_back(handoff, session_id, format!("adopt: {error}")));
        }
    };
    // The keeper's reader is parked and this daemon's reader has not been drained yet, so the
    // logged tail is published before any byte read after the acquire.
    let hub = service.output_hub();
    if starts_midstream {
        hub.mark_history_gap(session_id);
    }
    if !tail.is_empty() {
        hub.publish(session_id, tail);
    }
    service.pump_adopted_output(session_id.to_string(), output);
    Ok(())
}

/// Undoes every local adoption without sending the child EOF, then hands every PTY back.
fn give_all_back(service: &TerminalService, handoff: &mut HandoffClient, adopted: &[String]) {
    let runtime = tokio::runtime::Handle::try_current();
    for session_id in adopted {
        let undone = runtime
            .as_ref()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                runtime
                    .block_on(
                        service
                            .pty_manager()
                            .relinquish_transferred_session(session_id),
                    )
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = undone {
            tracing::warn!(session_id, %error, "undoing a keeper adoption failed");
        }
        service.output_hub().remove_session(session_id);
        if let Err(error) = handoff.release(session_id) {
            tracing::warn!(session_id, %error, "RELEASE_PTY failed; closing the handoff connection hands the PTY back");
        }
    }
}

/// Hands an acquired PTY back to the keeper and returns `reason`, extended when the release failed.
fn give_back(handoff: &mut HandoffClient, session_id: &str, reason: String) -> String {
    match handoff.release(session_id) {
        Ok(_) => reason,
        Err(error) => format!("{reason}; RELEASE_PTY: {error}"),
    }
}

/// A keeper stopped by a signal leaves its socket behind. Left there, every later start would treat
/// it as a live keeper and fail discovery, so it goes once the keeper is gone. Only a socket is
/// removed: anything else at that path is not the keeper's.
pub(crate) fn remove_stale_socket(socket: &Path) {
    use std::os::unix::fs::FileTypeExt as _;
    if std::fs::symlink_metadata(socket).is_ok_and(|meta| meta.file_type().is_socket()) {
        if let Err(error) = std::fs::remove_file(socket) {
            tracing::warn!(socket = %socket.display(), %error, "the retired keeper's socket could not be removed");
        }
    }
}

/// The newest `limit` bytes the keeper logged for the session, and whether they begin after the
/// session's first byte.
fn read_tail(pty: &DirectPty, limit: usize) -> Result<(Vec<u8>, bool), String> {
    let log = pty.log();
    let head = log.head();
    let from = log.start().max(head.saturating_sub(limit as u64));
    let mut tail = Vec::new();
    let mut after = from;
    while after < head && tail.len() < limit {
        let page = log
            .read(after, limit - tail.len())
            .map_err(|gap| format!("the keeper log no longer reaches offset {after}: {gap:?}"))?;
        if page.data.is_empty() {
            break;
        }
        after = after.saturating_add(page.data.len() as u64);
        tail.extend_from_slice(&page.data);
        if !page.more {
            break;
        }
    }
    Ok((tail, from > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead as _;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use ferryx_ptykeeper::protocol::{recv_frame, send_frame, Frame, Kind};

    use crate::daemon::keeper_session::{OwnershipRecord, SessionOwner};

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
            let crate_dir =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/ferryx-ptykeeper");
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
}
