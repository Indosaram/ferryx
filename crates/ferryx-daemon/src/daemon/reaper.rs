//! macOS handover predecessor `Reaper` for TCC responsibility lineage retention.
//!
//! On macOS, TCC privacy attributions (Local Network, Full Disk Access, etc.)
//! are evaluated against a child process's responsible parent. When a daemon
//! predecessor transfers sessions during handover and still has live local child
//! processes, exiting immediately severs that lineage.
//!
//! Instead, the retired predecessor enters a minimal `waitpid`-only reaper mode:
//! - closes daemon listening sockets and releases lock files,
//! - leaves `crash_supervisor`'s durable `legacy-<pid>-<disambiguator>.transaction`
//!   (`state: "retired"`) file completely intact so the supervisor classifies the
//!   event as a deliberate handover exit,
//! - loops on `waitpid` until every tracked child PID exits (or `SIGTERM`/`SIGINT`
//!   arrives),
//! - exits with status `0` (non-relaunch invariant).
//!
//! On non-macOS platforms this module compiles to a minimal no-op stub.

use crate::daemon::runtime_stage::MacosTccIdentity;
use std::path::Path;
use std::process::ExitCode;
#[cfg(target_os = "macos")]
use std::time::Duration;

/// Reason a retired predecessor entered reaper mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaperReason {
    /// Local child processes remain under a bundle-attributed macOS daemon.
    LocalChildrenBundleIdentity,
    /// Local child processes remain under a path-based macOS daemon.
    LocalChildrenPathBasedIdentity,
}

/// Decision produced by [`ReaperPolicy::decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaperDecision {
    /// No local children require lineage retention; exit cleanly now.
    ExitImmediately,
    /// Stay alive in a bare `waitpid`-only loop until tracked children exit.
    EnterReaper { reason: ReaperReason },
}

/// Pure policy deciding whether a retiring handover predecessor enters reaper mode.
pub struct ReaperPolicy;

impl ReaperPolicy {
    /// Returns whether the retiring daemon should enter reaper mode given its
    /// macOS TCC identity classification and the number of live local child PTYs.
    pub fn should_enter_reaper(tcc_identity: &MacosTccIdentity, local_child_count: usize) -> bool {
        matches!(
            Self::decide(tcc_identity, local_child_count),
            ReaperDecision::EnterReaper { .. }
        )
    }

    /// Classifies the retirement action for `tcc_identity` and `local_child_count`.
    pub fn decide(tcc_identity: &MacosTccIdentity, local_child_count: usize) -> ReaperDecision {
        if local_child_count == 0 {
            return ReaperDecision::ExitImmediately;
        }
        let reason = match tcc_identity {
            MacosTccIdentity::Bundle { .. } => ReaperReason::LocalChildrenBundleIdentity,
            MacosTccIdentity::PathBased { .. } => ReaperReason::LocalChildrenPathBasedIdentity,
        };
        ReaperDecision::EnterReaper { reason }
    }
}

/// Summary returned by [`run_reaper_loop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaperExit {
    /// Exit code reported by the reaper (always `0` for intentional handover retirement).
    pub exit_code: i32,
    /// Child PIDs that were confirmed exited/reaped before returning.
    pub reaped: Vec<u32>,
    /// Tracked child PIDs still alive when interrupted by `SIGTERM`/`SIGINT`.
    pub remaining: Vec<u32>,
    /// True when the loop exited early due to `SIGTERM` or `SIGINT`.
    pub interrupted_by_signal: bool,
}

/// Optional daemon resources to release before entering the `waitpid` loop.
///
/// The `crash_supervisor` durable `legacy-<pid>-<disambiguator>.transaction` file
/// is deliberately **not** accepted here and is never removed by the reaper.
#[derive(Debug, Default)]
pub struct ReaperCleanup<'a> {
    pub socket_paths: &'a [&'a Path],
    pub lock_paths: &'a [&'a Path],
}

/// Removes released socket/lock files while ignoring `NotFound`.
/// Never touches `legacy-*.transaction` files.
pub fn cleanup_daemon_paths(cleanup: &ReaperCleanup<'_>) {
    for path in cleanup.socket_paths.iter().chain(cleanup.lock_paths.iter()) {
        if is_transaction_file(path) {
            tracing::warn!(
                path = %path.display(),
                "Reaper refused to delete durable handover transaction file"
            );
            continue;
        }
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), %error, "Reaper failed to remove path");
            }
        }
    }
}

fn is_transaction_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("legacy-") && name.ends_with(".transaction"))
}

/// Enters reaper mode for `child_pids`, closing nothing else and returning `ExitCode::SUCCESS`.
///
/// On non-macOS targets this is a no-op returning `ExitCode::SUCCESS`.
pub fn enter_reaper_mode(child_pids: Vec<u32>) -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        let _ = macos::enter_reaper_mode(child_pids, Duration::from_millis(25));
        ExitCode::SUCCESS
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = child_pids;
        ExitCode::SUCCESS
    }
}

/// Enters reaper mode after releasing the provided socket/lock paths (leaving
/// `legacy-*.transaction` files untouched).
pub fn enter_reaper_mode_with_cleanup(
    child_pids: Vec<u32>,
    cleanup: &ReaperCleanup<'_>,
) -> ExitCode {
    cleanup_daemon_paths(cleanup);
    enter_reaper_mode(child_pids)
}

#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use super::ReaperExit;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_stop_signal(_sig: libc::c_int) {
        STOP_REQUESTED.store(true, Ordering::Release);
    }

    struct SignalGuard {
        prev_term: libc::sigaction,
        prev_int: libc::sigaction,
    }

    impl SignalGuard {
        fn install() -> Self {
            STOP_REQUESTED.store(false, Ordering::Release);
            // SAFETY: Plain POSIX sigaction setup with an async-signal-safe handler
            // that only stores to an AtomicBool.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handle_stop_signal as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = 0;

                let mut prev_term: libc::sigaction = std::mem::zeroed();
                let mut prev_int: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGTERM, &action, &mut prev_term);
                libc::sigaction(libc::SIGINT, &action, &mut prev_int);
                Self {
                    prev_term,
                    prev_int,
                }
            }
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            // SAFETY: Restores the previous signal dispositions saved in `install`.
            unsafe {
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            }
        }
    }

    /// Runs the bare `waitpid`-only loop until every tracked child exits or
    /// `SIGTERM`/`SIGINT` is received.
    pub(crate) fn enter_reaper_mode(child_pids: Vec<u32>, poll_interval: Duration) -> ReaperExit {
        let _signals = SignalGuard::install();
        run_reaper_loop(&child_pids, poll_interval, &STOP_REQUESTED)
    }

    /// Core loop parameterized by `stop_flag` so unit tests can verify clean
    /// interruption without modifying global process signal behavior.
    pub(crate) fn run_reaper_loop(
        child_pids: &[u32],
        poll_interval: Duration,
        stop_flag: &AtomicBool,
    ) -> ReaperExit {
        let own_pid = std::process::id();
        let mut seen = HashSet::new();
        let mut remaining: Vec<libc::pid_t> = child_pids
            .iter()
            .copied()
            .filter(|&pid| pid > 1 && pid != own_pid && seen.insert(pid))
            .filter_map(|pid| libc::pid_t::try_from(pid).ok())
            .collect();
        let mut reaped = Vec::new();
        let mut interrupted_by_signal = false;

        while !remaining.is_empty() {
            if stop_flag.load(Ordering::Acquire) {
                interrupted_by_signal = true;
                break;
            }

            let mut still_alive = Vec::with_capacity(remaining.len());
            for pid in remaining {
                let mut status: libc::c_int = 0;
                // SAFETY: `status` is a valid out-pointer and `pid > 1`.
                let res = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                if res == pid {
                    if let Ok(u) = u32::try_from(pid) {
                        reaped.push(u);
                    }
                } else if res == 0 {
                    still_alive.push(pid);
                } else {
                    let err = std::io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(libc::EINTR) => still_alive.push(pid),
                        // ECHILD means already reaped or not a direct child: stop tracking.
                        Some(libc::ECHILD) => {
                            if let Ok(u) = u32::try_from(pid) {
                                reaped.push(u);
                            }
                        }
                        _ => {
                            if let Ok(u) = u32::try_from(pid) {
                                reaped.push(u);
                            }
                        }
                    }
                }
            }
            remaining = still_alive;

            if !remaining.is_empty() {
                if stop_flag.load(Ordering::Acquire) {
                    interrupted_by_signal = true;
                    break;
                }
                std::thread::sleep(poll_interval);
            }
        }

        ReaperExit {
            exit_code: 0,
            reaped,
            remaining: remaining
                .into_iter()
                .filter_map(|pid| u32::try_from(pid).ok())
                .collect(),
            interrupted_by_signal,
        }
    }
}
