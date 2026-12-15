//! Automatic retirement of older daemon generations (IS-5, GAP-5).
//!
//! A predecessor that predates cooperative drain (1207.1, 1212.1) never releases its retained SSH
//! and paired sessions, and one whose only retained session is a paired session to an offline
//! machine (1208.2) idles forever: nothing in the handover path ends either, and every one of them
//! keeps its own scrollback budget resident. The active daemon therefore retires them itself
//! ([`DaemonSessionService::retire_predecessors`], run on start and then periodically while any
//! route remains). Each retirement runs under `SessionRouter::recovery_lock` and a
//! `retain_request` guard, the same guards as `drain_retained_session`:
//!
//! 1. the pid must be a predecessor this daemon routes to (`SessionRouter::legacy_peers`), never
//!    this daemon, and its start time must equal the one listed, so a reused pid is never touched
//!    (`PREDECESSOR_NOT_FOUND`, `PREDECESSOR_IDENTITY`);
//! 2. the sessions the predecessor runs itself must equal the sessions that were listed
//!    (`SESSIONS_CHANGED`). A generation's `ListSessions` also reports every session it routes to
//!    its own predecessors, so a chain (1212.1 routing 1207.1's sessions) would otherwise claim
//!    sessions it does not run; its own sessions are its own `DescribeLiveSessions` table, which
//!    no generation aggregates, and naming an inherited one is refused
//!    (`PREDECESSOR_SESSION_INHERITED`). None may be a local PTY (`PREDECESSOR_HAS_LOCAL_SESSIONS`);
//!    every one must be routed here and have a retained record this daemon can restore
//!    (`RETAINED_RECORD_MISSING`); and none may still be routed by another live generation or
//!    another socket's handover route (`PREDECESSOR_SESSION_SHARED`), since that generation would
//!    become a second controller once this one exits. Every check only reads: a refusal leaves the
//!    routes as they were;
//! 3. sessions a draining predecessor releases are adopted first (`drain_retained_session`);
//! 4. only then, with the predecessor pinned by a connected socket whose peer pid is `pid`, it gets
//!    SIGTERM, never SIGKILL. It must be confirmed dead within 15 s (`PREDECESSOR_STILL_ALIVE`) and
//!    stay dead for 5 s (`PREDECESSOR_RESPAWNED`) before the remaining sessions are restored here
//!    from their retained records, and the route is pruned once it holds nothing. Inherited ids
//!    leave this route only while another generation still routes them.
//!
//! The pin does not delay the exit: `shutdown_gracefully` in all three generations waits for the
//! vault, the remote-session flush and tunnel children, never for client connections on the
//! daemon socket (`3b23dc608:src-tauri/src/daemon/server.rs:6296-6326`,
//! `dff47b9c2:src-tauri/src/daemon/server.rs:6326-6356`,
//! `v2026.1212.1:src-tauri/src/daemon/server.rs:6698-6735`), and `exit(0)` follows it.
//!
//! Why SIGTERM is safe for the generations this exists for (checked against their source):
//! - 1207.1 (`3b23dc608`), 1208.2 (`dff47b9c2`) and v2026.1212.1 own SIGTERM and call
//!   `shutdown_gracefully` then `exit(0)`: `3b23dc608:src-tauri/src/cli.rs:5476-5483`,
//!   `dff47b9c2:src-tauri/src/cli.rs:5476-5483`, `v2026.1212.1:src-tauri/src/cli.rs:5929-5944`.
//! - The remote session table is persisted additively under a flock sidecar
//!   (`v2026.1212.1:src-tauri/src/daemon/session_service.rs:2714-2790`), so the records this daemon
//!   restores from survive the predecessor's shutdown.
//! - Shutdown kills no remote helper, and the helper keeps each PTY with a 512 KiB ring
//!   (`v2026.1212.1:src-tauri/src/ferryx_scope/ssh/helper.rs:34`), so the remote programs live on.
//! - The crash supervisor treats exit 0 as intentional (`crash_supervisor.rs` module doc), and
//!   launchd `KeepAlive { SuccessfulExit = false }` does not relaunch exit 0; a relaunch is still
//!   checked for.
//!
//! A refusal touches nothing and is retried on the next pass: a local PTY ends, a remote record is
//! written, a newer generation is retired first. Generations are tried newest first, so in a chain
//! the one that routes an older generation's sessions goes before the one that runs them.
//!
//! Windows has no such path: daemon generations there do not hand sessions over, so nothing runs.

#[cfg(unix)]
use super::DaemonSessionService;
#[cfg(unix)]
use crate::daemon::protocol::{DaemonRequest, DaemonResponse, LiveSessionKind};
#[cfg(unix)]
use crate::daemon::proxy::LegacyPeer;
#[cfg(unix)]
use crate::daemon::supervisor_peer::ProcError;
#[cfg(unix)]
use std::collections::{BTreeMap, BTreeSet, HashSet};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
pub(crate) const PREDECESSOR_NOT_FOUND: &str = "PREDECESSOR_NOT_FOUND";
#[cfg(unix)]
pub(crate) const PREDECESSOR_IDENTITY: &str = "PREDECESSOR_IDENTITY";
#[cfg(unix)]
pub(crate) const PREDECESSOR_UNREACHABLE: &str = "PREDECESSOR_UNREACHABLE";
#[cfg(unix)]
pub(crate) const SESSIONS_CHANGED: &str = "SESSIONS_CHANGED";
#[cfg(unix)]
pub(crate) const PREDECESSOR_SESSION_INHERITED: &str = "PREDECESSOR_SESSION_INHERITED";
#[cfg(unix)]
pub(crate) const PREDECESSOR_SESSION_SHARED: &str = "PREDECESSOR_SESSION_SHARED";
#[cfg(unix)]
pub(crate) const PREDECESSOR_HAS_LOCAL_SESSIONS: &str = "PREDECESSOR_HAS_LOCAL_SESSIONS";
#[cfg(unix)]
pub(crate) const RETAINED_RECORD_MISSING: &str = "RETAINED_RECORD_MISSING";
#[cfg(unix)]
pub(crate) const PREDECESSOR_SIGNAL_FAILED: &str = "PREDECESSOR_SIGNAL_FAILED";
#[cfg(unix)]
pub(crate) const PREDECESSOR_STILL_ALIVE: &str = "PREDECESSOR_STILL_ALIVE";
#[cfg(unix)]
pub(crate) const PREDECESSOR_RESPAWNED: &str = "PREDECESSOR_RESPAWNED";
#[cfg(unix)]
pub(crate) const RESTORE_FAILED: &str = "RESTORE_FAILED";
#[cfg(unix)]
pub(crate) const HOST_UNAVAILABLE: &str = "HOST_UNAVAILABLE";

/// How long after start the first pass waits, so a predecessor finishing a cooperative drain exits
/// on its own (`spawn_post_handover_drain` watches it for 15 s) before anything is signalled.
#[cfg(unix)]
pub(crate) const FIRST_PASS_DELAY: Duration = Duration::from_secs(30);
/// Between passes while any older generation is still routed here. A refusal (a local terminal
/// still open, a handover committing) clears on its own, so the next pass simply tries again.
#[cfg(unix)]
pub(crate) const PASS_INTERVAL: Duration = Duration::from_secs(60);

/// One older daemon generation this daemon routes to.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PredecessorInfo {
    pub(crate) pid: u32,
    /// Process start time as `supervisor_peer::proc_info` reads it; retirement re-checks it.
    pub(crate) start: u64,
    /// From the executable path segment `daemon-runtime/<version>-<hash>/`; `None` when unreadable.
    pub(crate) version: Option<String>,
    /// The sessions it runs itself (its `DescribeLiveSessions`).
    pub(crate) session_ids: Vec<String>,
    /// Resident memory; `None` when unreadable.
    pub(crate) rss_bytes: Option<u64>,
}

/// What retirement did with one of the predecessor's sessions.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RetireSessionOutcome {
    /// Released by a draining predecessor and adopted here before any signal.
    Drained,
    /// Restored here from its retained record after the predecessor exited.
    Restored,
    /// Could not be restored; `code` and `details` say why.
    Failed,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetireSessionResult {
    pub(crate) session_id: String,
    pub(crate) outcome: RetireSessionOutcome,
    pub(crate) code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) details: Option<serde_json::Value>,
}

/// Why one generation was not retired. Nothing was signalled unless `code` says it was
/// (`PREDECESSOR_STILL_ALIVE`, `PREDECESSOR_RESPAWNED`).
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) details: Option<serde_json::Value>,
}

/// A refused `retain_request`: a committing handover is busy and worth retrying shortly, so it keeps
/// its own `HANDOVER_BUSY` code; anything else (a retired daemon, no capacity) is unavailable.
#[cfg(unix)]
pub(crate) fn retain_refusal(error: String) -> Refusal {
    let code = if crate::daemon::handover::is_spawn_gate_busy(&error) {
        crate::daemon::handover::HANDOVER_BUSY
    } else {
        HOST_UNAVAILABLE
    };
    refusal(code, error, None)
}

#[cfg(unix)]
fn refusal(
    code: &'static str,
    message: impl Into<String>,
    details: Option<serde_json::Value>,
) -> Refusal {
    Refusal {
        code,
        message: message.into(),
        details,
    }
}

/// The only process-level actions retirement takes. Production uses [`Sigterm`]; tests substitute
/// an implementation that stops an in-process predecessor instead.
#[cfg(unix)]
pub(crate) trait PredecessorSignal: Send + Sync {
    /// Asks `pid` to shut down gracefully. [`Sigterm`] sends SIGTERM; nothing in this module ever
    /// sends a stronger signal.
    fn terminate(&self, pid: u32) -> std::io::Result<()>;

    /// The pid serving the far end of a connected predecessor socket.
    fn peer_pid(&self, stream: &tokio::net::UnixStream) -> Option<u32> {
        use std::os::unix::io::AsRawFd;
        crate::daemon::supervisor_peer::peer_pid(stream.as_raw_fd())
    }

    /// Pids currently running `executable`.
    fn pids_running(&self, executable: &Path) -> Vec<u32> {
        pids_running(executable)
    }
}

/// SIGTERM, which every retirable generation handles with a graceful `exit(0)`.
#[cfg(unix)]
pub(crate) struct Sigterm;

#[cfg(unix)]
impl PredecessorSignal for Sigterm {
    fn terminate(&self, pid: u32) -> std::io::Result<()> {
        // pid 0 and negative values address process groups, never one predecessor.
        let pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: kill delivers SIGTERM to one positive pid; no memory is passed.
        if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

/// How long retirement waits for the predecessor to exit and to stay gone.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetireTimings {
    pub(crate) exit_timeout: Duration,
    pub(crate) poll_interval: Duration,
    pub(crate) respawn_window: Duration,
}

#[cfg(unix)]
impl RetireTimings {
    pub(crate) const PRODUCTION: Self = Self {
        exit_timeout: Duration::from_secs(15),
        poll_interval: Duration::from_millis(250),
        respawn_window: Duration::from_secs(5),
    };
}

#[cfg(unix)]
struct ProcessView {
    start: u64,
    executable: Option<PathBuf>,
    rss_bytes: Option<u64>,
}

#[cfg(unix)]
fn inspect(pid: u32) -> Result<ProcessView, ProcError> {
    let info = crate::daemon::supervisor_peer::proc_info(pid)?;
    Ok(ProcessView {
        start: info.start,
        executable: executable_path(pid),
        rss_bytes: resident_bytes(pid),
    })
}

#[cfg(unix)]
async fn inspect_blocking(pid: u32) -> Result<ProcessView, ProcError> {
    crate::ipc::run_blocking(move || Ok(inspect(pid)))
        .await
        .unwrap_or(Err(ProcError::Unreadable))
}

#[cfg(unix)]
async fn pids_running_blocking(
    signal: &Arc<dyn PredecessorSignal>,
    executable: &Path,
) -> HashSet<u32> {
    let signal = Arc::clone(signal);
    let executable = executable.to_path_buf();
    crate::ipc::run_blocking(move || Ok(signal.pids_running(&executable)))
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// The generation version from an executable under `daemon-runtime/<version>-<hash>/`.
#[cfg(unix)]
pub(crate) fn runtime_version(executable: &Path) -> Option<String> {
    let mut components = executable.components();
    while let Some(component) = components.next() {
        if component.as_os_str() == "daemon-runtime" {
            let generation = components.next()?.as_os_str().to_str()?;
            let (version, _hash) = generation.rsplit_once('-')?;
            return (!version.is_empty()).then(|| version.to_owned());
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn executable_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
fn executable_path(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buffer = vec![0u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let capacity = u32::try_from(buffer.len()).ok()?;
    // SAFETY: proc_pidpath writes at most `capacity` bytes into `buffer`.
    let written = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), capacity) };
    let written = usize::try_from(written)
        .ok()
        .filter(|written| *written > 0)?;
    buffer.truncate(written);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn executable_path(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    pages.checked_mul(u64::try_from(page).ok()?)
}

#[cfg(target_os = "macos")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    // SAFETY: the buffer is exactly one proc_taskinfo, which is what PROC_PIDTASKINFO writes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: the struct was zero-initialised, and a full-size answer overwrote all of it.
    (written == size).then(|| unsafe { info.assume_init() }.pti_resident_size)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn pids_running(executable: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| executable_path(*pid).as_deref() == Some(executable))
        .collect()
}

#[cfg(target_os = "macos")]
fn pids_running(executable: &Path) -> Vec<u32> {
    // SAFETY: a null buffer asks only for the number of pids.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    let mut pids: Vec<libc::c_int> = vec![0; count + 64];
    let Ok(bytes) = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::c_int>()) else {
        return Vec::new();
    };
    // SAFETY: `pids` holds `bytes` bytes.
    let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(filled).unwrap_or(0).min(pids.len()));
    pids.into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0 && executable_path(*pid).as_deref() == Some(executable))
        .collect()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn pids_running(_executable: &Path) -> Vec<u32> {
    Vec::new()
}

/// One generation's sessions, split by who runs them.
#[cfg(unix)]
struct GenerationSessions {
    /// What it runs itself, with the kind: its own `DescribeLiveSessions`, never aggregated.
    own: BTreeMap<String, LiveSessionKind>,
    /// What its `ListSessions` reports only because it routes them to an older generation.
    inherited: BTreeSet<String>,
}

/// Both answers come from plain requests that leave this daemon's route to `peer` untouched
/// (`LegacyPeer::list_sessions` would overwrite and persist it). Every generation this exists for
/// serves `DescribeLiveSessions` from its own terminal table
/// (`3b23dc608:src-tauri/src/daemon/server.rs:8806-8816`).
#[cfg(unix)]
async fn generation_sessions(peer: &LegacyPeer) -> Result<GenerationSessions, String> {
    let listed = match peer.send_request(&DaemonRequest::ListSessions).await? {
        DaemonResponse::ListSessionsOk { sessions, .. } => sessions,
        other => return Err(format!("Unexpected answer listing sessions: {other:?}")),
    };
    let live = match peer
        .send_request(&DaemonRequest::DescribeLiveSessions)
        .await?
    {
        DaemonResponse::DescribeLiveSessionsOk { sessions, .. } => sessions,
        other => {
            return Err(format!(
                "Unexpected answer describing live sessions: {other:?}"
            ))
        }
    };
    let own: BTreeMap<String, LiveSessionKind> = live
        .into_iter()
        .map(|session| (session.backend_id, session.kind))
        .collect();
    let inherited = listed
        .into_iter()
        .filter(|id| !own.contains_key(id))
        .collect();
    Ok(GenerationSessions { own, inherited })
}

#[cfg(unix)]
fn session_result(
    session_id: &str,
    outcome: RetireSessionOutcome,
    code: Option<&str>,
    details: Option<serde_json::Value>,
) -> RetireSessionResult {
    RetireSessionResult {
        session_id: session_id.to_owned(),
        outcome,
        code: code.map(str::to_owned),
        details,
    }
}

#[cfg(unix)]
impl DaemonSessionService {
    /// Every older generation this daemon routes to that is still running and answers for its
    /// sessions, newest first. One that does not answer cannot be retired and is left out (and
    /// logged).
    pub(crate) async fn list_predecessors(&self) -> Vec<PredecessorInfo> {
        let mut predecessors = Vec::new();
        for peer in self.session_router.legacy_peers() {
            let Some(pid) = peer.pid().filter(|pid| *pid != std::process::id()) else {
                continue;
            };
            let Ok(process) = inspect_blocking(pid).await else {
                continue;
            };
            let session_ids = match generation_sessions(&peer).await {
                Ok(sessions) => sessions.own.into_keys().collect(),
                Err(error) => {
                    tracing::warn!(pid, %error, "An older daemon generation did not list its sessions");
                    continue;
                }
            };
            predecessors.push(PredecessorInfo {
                pid,
                start: process.start,
                version: process.executable.as_deref().and_then(runtime_version),
                session_ids,
                rss_bytes: process.rss_bytes,
            });
        }
        // A newer generation routes the sessions of older ones, so it has to go first: retiring an
        // older one while a newer one still routes its session is refused (`PREDECESSOR_SESSION_SHARED`).
        predecessors.sort_by_key(|predecessor| std::cmp::Reverse(predecessor.start));
        predecessors
    }

    /// One automatic pass: tries to retire every listed older generation, newest first, and logs
    /// each outcome. Returns how many were retired. A refusal leaves that generation untouched and
    /// is retried on the next pass.
    pub(crate) async fn retire_predecessors(
        &self,
        paired_hosts: &crate::paired_host::service::PairedHostService,
    ) -> usize {
        self.retire_predecessors_with(paired_hosts, Arc::new(Sigterm), RetireTimings::PRODUCTION)
            .await
    }

    pub(crate) async fn retire_predecessors_with(
        &self,
        paired_hosts: &crate::paired_host::service::PairedHostService,
        signal: Arc<dyn PredecessorSignal>,
        timings: RetireTimings,
    ) -> usize {
        let mut retired = 0;
        // Retiring one generation can unblock another (it was the one still routing the other's
        // sessions), so the pass repeats until a round retires nothing.
        loop {
            let before = retired;
            for predecessor in self.list_predecessors().await {
                retired += usize::from(
                    self.retire_one(predecessor, paired_hosts, &signal, timings)
                        .await,
                );
            }
            if retired == before {
                return retired;
            }
        }
    }

    async fn retire_one(
        &self,
        predecessor: PredecessorInfo,
        paired_hosts: &crate::paired_host::service::PairedHostService,
        signal: &Arc<dyn PredecessorSignal>,
        timings: RetireTimings,
    ) -> bool {
        let PredecessorInfo {
            pid,
            start,
            version,
            session_ids,
            rss_bytes,
        } = predecessor;
        match self
            .retire_predecessor_with(
                pid,
                start,
                session_ids,
                paired_hosts,
                Arc::clone(signal),
                timings,
            )
            .await
        {
            Ok(results) => {
                let failed = results
                    .iter()
                    .filter(|r| r.outcome == RetireSessionOutcome::Failed)
                    .count();
                tracing::info!(
                    pid,
                    version = version.as_deref().unwrap_or("unknown"),
                    rss_bytes,
                    sessions = results.len(),
                    failed,
                    results = %serde_json::to_string(&results).unwrap_or_default(),
                    "Retired an older daemon generation"
                );
                true
            }
            Err(refused) => {
                tracing::info!(
                    pid,
                    version = version.as_deref().unwrap_or("unknown"),
                    rss_bytes,
                    code = refused.code,
                    message = %refused.message,
                    details = %refused.details.map(|d| d.to_string()).unwrap_or_default(),
                    "Kept an older daemon generation running; retrying on the next pass"
                );
                false
            }
        }
    }

    /// Retires one older generation whose `start` and own sessions still match what was listed.
    pub(crate) async fn retire_predecessor_with(
        &self,
        pid: u32,
        start: u64,
        confirm_sessions: Vec<String>,
        paired_hosts: &crate::paired_host::service::PairedHostService,
        signal: Arc<dyn PredecessorSignal>,
        timings: RetireTimings,
    ) -> Result<Vec<RetireSessionResult>, Refusal> {
        let _recovery = self.session_router.recovery_lock.lock().await;
        let Some(handover) = self.handover_manager.upgrade() else {
            return Err(refusal(
                HOST_UNAVAILABLE,
                "This daemon is shutting down",
                None,
            ));
        };
        let _retirement = handover
            .retain_request(self.terminal_service.clone())
            .map_err(retain_refusal)?;
        self.retire_locked(
            pid,
            start,
            &confirm_sessions,
            paired_hosts,
            &signal,
            timings,
        )
        .await
        .map_err(|refused| *refused)
    }

    async fn retire_locked(
        &self,
        pid: u32,
        start: u64,
        confirm_sessions: &[String],
        paired_hosts: &crate::paired_host::service::PairedHostService,
        signal: &Arc<dyn PredecessorSignal>,
        timings: RetireTimings,
    ) -> Result<Vec<RetireSessionResult>, Box<Refusal>> {
        let peer = self
            .session_router
            .legacy_peers()
            .into_iter()
            .find(|peer| peer.pid() == Some(pid))
            .filter(|_| pid != std::process::id())
            .ok_or_else(|| {
                refusal(
                    PREDECESSOR_NOT_FOUND,
                    format!("No older daemon generation with pid {pid} is routed here"),
                    Some(serde_json::json!({ "pid": pid })),
                )
            })?;
        check_identity(pid, start).await?;

        let sessions = generation_sessions(&peer).await.map_err(|error| {
            refusal(
                PREDECESSOR_UNREACHABLE,
                error,
                Some(serde_json::json!({ "pid": pid })),
            )
        })?;
        let confirmed: BTreeSet<&String> = confirm_sessions.iter().collect();
        let inherited: Vec<&String> = confirmed
            .iter()
            .copied()
            .filter(|id| sessions.inherited.contains(*id))
            .collect();
        if !inherited.is_empty() {
            return Err(Box::new(refusal(
                PREDECESSOR_SESSION_INHERITED,
                "Some confirmed sessions belong to an older generation this one only routes to",
                Some(serde_json::json!({
                    "pid": pid,
                    "sessionIds": inherited,
                    "inheritedSessionIds": sessions.inherited,
                })),
            )));
        }
        let listed: BTreeSet<String> = sessions.own.keys().cloned().collect();
        if listed.iter().collect::<BTreeSet<_>>() != confirmed {
            return Err(Box::new(refusal(
                SESSIONS_CHANGED,
                "The older daemon generation's sessions changed since they were confirmed",
                Some(serde_json::json!({
                    "pid": pid,
                    "sessionIds": listed,
                    "inheritedSessionIds": sessions.inherited,
                })),
            )));
        }
        let local: Vec<&String> = sessions
            .own
            .iter()
            .filter(|(_, kind)| **kind == LiveSessionKind::Local)
            .map(|(id, _)| id)
            .collect();
        let mut missing = Vec::new();
        for id in &listed {
            if sessions.own.get(id) == Some(&LiveSessionKind::Local) {
                continue;
            }
            if !peer.contains_session(id) || self.load_retained_source(id).await.is_err() {
                missing.push(id.clone());
            }
        }
        if !local.is_empty() {
            return Err(Box::new(refusal(
                PREDECESSOR_HAS_LOCAL_SESSIONS,
                "The older daemon generation still runs local terminals that would end with it",
                Some(serde_json::json!({ "pid": pid, "sessionIds": local })),
            )));
        }
        if !missing.is_empty() {
            return Err(Box::new(refusal(
                RETAINED_RECORD_MISSING,
                "Some sessions of the older daemon generation have no record this daemon can restore",
                Some(serde_json::json!({ "pid": pid, "sessionIds": missing })),
            )));
        }
        // An inherited session this daemon reaches only through `peer` would be cut off by the
        // signal: the older generation that runs it must be routed here directly first.
        let others = self.other_peers(&peer);
        let stranded: Vec<&String> = sessions
            .inherited
            .iter()
            .filter(|id| {
                peer.contains_session(id) && !others.iter().any(|other| other.contains_session(id))
            })
            .collect();
        if !stranded.is_empty() {
            return Err(Box::new(refusal(
                PREDECESSOR_SESSION_INHERITED,
                "Some sessions routed through this generation run in an older one this daemon does not route to",
                Some(serde_json::json!({ "pid": pid, "inheritedSessionIds": stranded })),
            )));
        }
        let shared = self.routed_elsewhere(&peer, &listed).await;
        if !shared.is_empty() {
            let (ids, owners): (Vec<_>, Vec<_>) = shared.into_iter().unzip();
            return Err(Box::new(refusal(
                PREDECESSOR_SESSION_SHARED,
                "Another daemon generation still routes some of these sessions; retire it first",
                Some(serde_json::json!({ "pid": pid, "sessionIds": ids, "routedBy": owners })),
            )));
        }

        let mut results = Vec::new();
        let mut remaining = Vec::new();
        for id in &listed {
            match self.drain_retained_session_locked(id, paired_hosts).await {
                Ok(true) => results.push(session_result(
                    id,
                    RetireSessionOutcome::Drained,
                    None,
                    None,
                )),
                Ok(false) => remaining.push(id.clone()),
                Err(error) => {
                    tracing::warn!(session_id = %id, %error, "Drain before retirement failed; restoring after the predecessor exits");
                    remaining.push(id.clone());
                }
            }
        }

        if !remaining.is_empty() || listed.is_empty() {
            let pin = self
                .stop_predecessor(&peer, pid, start, signal, timings, &results)
                .await?;
            for id in &remaining {
                let recovered = self.recover_retained_session_locked(id, paired_hosts).await;
                if recovered.is_ok() {
                    self.prune_from_dead_peers(&peer, id).await;
                }
                let restored = match recovered {
                    Ok(())
                        if self
                            .session_router
                            .find_legacy_peer_for_session(id)
                            .is_none() =>
                    {
                        session_result(id, RetireSessionOutcome::Restored, None, None)
                    }
                    Ok(()) => session_result(
                        id,
                        RetireSessionOutcome::Failed,
                        Some(RESTORE_FAILED),
                        Some(serde_json::json!({
                            "message": "The session is still routed to the retired generation"
                        })),
                    ),
                    Err(message) => session_result(
                        id,
                        RetireSessionOutcome::Failed,
                        Some(RESTORE_FAILED),
                        Some(serde_json::json!({ "message": message })),
                    ),
                };
                results.push(restored);
            }
            drop(pin);
        }

        let handled = results
            .iter()
            .filter(|result| result.outcome != RetireSessionOutcome::Failed)
            .map(|result| result.session_id.clone());
        // Inherited sessions stay reachable through the older generation that runs them.
        for id in handled.chain(sessions.inherited.iter().cloned()) {
            peer.remove_session(&id);
        }
        if let Err(error) = peer.persist_sessions().await {
            tracing::warn!(pid, %error, "Retired an older daemon generation but could not update its handover route");
        }
        if peer.session_ids().is_empty() {
            self.session_router.remove_legacy_peer(&peer);
        }
        Ok(results)
    }

    /// A session restored here is served by this daemon now. A generation confirmed dead that still
    /// lists it keeps a stale route to nowhere, so that route drops the id and is persisted, and a
    /// dead generation left routing nothing is removed. This is cleanup only: the restore outcome
    /// does not depend on it, because a restored id is served locally and no longer resolves to a
    /// legacy route. `routed_elsewhere` already refused every live generation that claims an id
    /// being restored, so only dead routes can remain here.
    async fn prune_from_dead_peers(&self, peer: &Arc<LegacyPeer>, id: &str) {
        for other in self.other_peers(peer) {
            if !other.contains_session(id) || !other.confirmed_dead().await {
                continue;
            }
            other.remove_session(id);
            if let Err(error) = other.persist_sessions().await {
                tracing::warn!(session_id = id, %error, "Restored a retired generation's session but could not prune a dead generation's route");
            }
            if other.session_ids().is_empty() {
                self.session_router.remove_legacy_peer(&other);
            }
        }
    }

    fn other_peers(&self, peer: &Arc<LegacyPeer>) -> Vec<Arc<LegacyPeer>> {
        self.session_router
            .legacy_peers()
            .into_iter()
            .filter(|other| !Arc::ptr_eq(other, peer))
            .collect()
    }

    /// Sessions of `ids` that something other than `peer` still claims, with who claims them: a
    /// live adopted generation that routes the id, either on this daemon's route to it or in its own
    /// session table (a chain: on the Air 1212.1 and 1208.2 both route 1207.1's sessions, while this
    /// daemon's routes to them list only their own), or another socket's handover route. A
    /// generation confirmed dead can no longer take a session over and does not count; one that
    /// does not answer is counted as claiming every id, so retirement stays refused.
    async fn routed_elsewhere(
        &self,
        peer: &Arc<LegacyPeer>,
        ids: &BTreeSet<String>,
    ) -> Vec<(String, serde_json::Value)> {
        let mut shared = Vec::new();
        for other in self.other_peers(peer) {
            if ids.is_empty() || other.confirmed_dead().await {
                continue;
            }
            let routed_by_other = match generation_sessions(&other).await {
                Ok(sessions) => sessions.inherited,
                Err(error) => {
                    tracing::warn!(pid = other.pid(), %error, "An older daemon generation did not list its sessions; treating it as routing them");
                    ids.clone()
                }
            };
            for id in ids
                .iter()
                .filter(|id| other.contains_session(id) || routed_by_other.contains(*id))
            {
                shared.push((id.clone(), serde_json::json!({ "pid": other.pid() })));
            }
        }
        let manifest_path = peer.socket_path().with_file_name("handover_routes.json");
        let manifest = crate::ipc::run_blocking(move || {
            Ok(crate::daemon::manifest::HandoverManifest::load_from_path(
                &manifest_path,
            ))
        })
        .await
        .unwrap_or_default();
        for route in manifest
            .routes
            .iter()
            .filter(|route| route.legacy_socket_path != peer.socket_path())
        {
            for id in route.sessions.iter().filter(|id| ids.contains(*id)) {
                if !shared.iter().any(|(known, _)| known == id) {
                    shared.push((
                        id.clone(),
                        serde_json::json!({ "route": route.legacy_socket_path }),
                    ));
                }
            }
        }
        shared
    }

    /// Sends SIGTERM once the predecessor is pinned and proven to still be `pid` at `start`, then
    /// waits for it to be confirmed dead and to stay gone. The returned stream is the pin; the
    /// caller keeps it until the remaining sessions are restored.
    async fn stop_predecessor(
        &self,
        peer: &Arc<LegacyPeer>,
        pid: u32,
        start: u64,
        signal: &Arc<dyn PredecessorSignal>,
        timings: RetireTimings,
        drained: &[RetireSessionResult],
    ) -> Result<tokio::net::UnixStream, Box<Refusal>> {
        let path = peer.socket_path().to_path_buf();
        crate::ipc::run_blocking(move || {
            crate::daemon::server::validate_runtime_socket_path(&path)
                .map_err(crate::ipc::IpcError::internal)
        })
        .await
        .map_err(|error| {
            refusal(
                PREDECESSOR_IDENTITY,
                error.to_string(),
                Some(serde_json::json!({ "pid": pid })),
            )
        })?;
        let pin = tokio::net::UnixStream::connect(peer.socket_path())
            .await
            .map_err(|error| {
                refusal(
                    PREDECESSOR_UNREACHABLE,
                    error.to_string(),
                    Some(serde_json::json!({ "pid": pid })),
                )
            })?;
        let served_by = signal.peer_pid(&pin);
        if served_by != Some(pid) {
            return Err(Box::new(refusal(
                PREDECESSOR_IDENTITY,
                "The older daemon generation's socket is served by another process",
                Some(serde_json::json!({ "pid": pid, "peerPid": served_by })),
            )));
        }
        let executable = crate::ipc::run_blocking(move || Ok(executable_path(pid)))
            .await
            .ok()
            .flatten();
        let existing = match executable.as_deref() {
            Some(executable) => pids_running_blocking(signal, executable).await,
            None => HashSet::new(),
        };
        // Re-read right before the signal: the pin proves the socket's server, this proves the pid
        // still names the process the owner confirmed.
        let process = check_identity(pid, start).await?;
        if process.executable != executable {
            return Err(Box::new(refusal(
                PREDECESSOR_IDENTITY,
                "The older daemon generation's executable changed while it was being checked",
                Some(serde_json::json!({ "pid": pid })),
            )));
        }

        signal.terminate(pid).map_err(|error| {
            refusal(
                PREDECESSOR_SIGNAL_FAILED,
                error.to_string(),
                Some(serde_json::json!({ "pid": pid })),
            )
        })?;
        tracing::info!(pid, start, "Sent SIGTERM to an older daemon generation");

        let deadline = tokio::time::Instant::now() + timings.exit_timeout;
        while !peer.confirmed_dead().await {
            if tokio::time::Instant::now() >= deadline {
                return Err(Box::new(refusal(
                    PREDECESSOR_STILL_ALIVE,
                    "The older daemon generation did not exit after SIGTERM",
                    Some(serde_json::json!({ "pid": pid, "results": drained })),
                )));
            }
            tokio::time::sleep(timings.poll_interval).await;
        }
        if let Some(executable) = process.executable.as_deref() {
            tokio::time::sleep(timings.respawn_window).await;
            let respawned: Vec<u32> = pids_running_blocking(signal, executable)
                .await
                .into_iter()
                .filter(|other| !existing.contains(other) && *other != std::process::id())
                .collect();
            if !respawned.is_empty() {
                return Err(Box::new(refusal(
                    PREDECESSOR_RESPAWNED,
                    "The older daemon generation was started again after it exited",
                    Some(serde_json::json!({ "pid": pid, "pids": respawned, "results": drained })),
                )));
            }
        }
        Ok(pin)
    }
}

#[cfg(unix)]
async fn check_identity(pid: u32, start: u64) -> Result<ProcessView, Box<Refusal>> {
    match inspect_blocking(pid).await {
        Ok(process) if process.start == start => Ok(process),
        Ok(process) => Err(Box::new(refusal(
            PREDECESSOR_IDENTITY,
            "The pid now names a different process than the one confirmed",
            Some(
                serde_json::json!({ "pid": pid, "expectedStart": start, "actualStart": process.start }),
            ),
        ))),
        Err(ProcError::Vanished) => Err(Box::new(refusal(
            PREDECESSOR_NOT_FOUND,
            "The older daemon generation has already exited",
            Some(serde_json::json!({ "pid": pid })),
        ))),
        Err(ProcError::Unreadable) => Err(Box::new(refusal(
            PREDECESSOR_IDENTITY,
            "The older daemon generation's process cannot be read",
            Some(serde_json::json!({ "pid": pid })),
        ))),
    }
}
