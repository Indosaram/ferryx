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
pub fn wait_until_gone(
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
        service.forget_adopted_end(session_id);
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
