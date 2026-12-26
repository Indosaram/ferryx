use crate::daemon::instance_lock::DaemonLockFiles;
use crate::daemon::manifest::{HandoverManifest, HandoverRoute};
use crate::terminal::TerminalService;
pub(crate) use ferryx_daemon_client::daemon::handover::COMMIT_DRAIN_DEADLINE;
pub(crate) use ferryx_daemon_client::daemon::handover::HANDOVER_BUSY;
use ferryx_foundation::runtime_paths::get_runtime_dir;
use parking_lot::{Mutex, RwLock};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot};

#[cfg(any(not(unix), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpgradeAction {
    /// Session-preserving handover or an idle re-exec may proceed.
    Proceed,
    /// The platform cannot upgrade without ending live sessions.
    Refuse { live_sessions: usize },
}

#[cfg(test)]
impl UpgradeAction {
    pub(crate) fn is_proceed(self) -> bool {
        matches!(self, Self::Proceed)
    }
}

/// Opt-in gate for the non-unix idle restart. Default OFF: without it the platform keeps the
/// refusal-only behavior, so a defect in the Windows-only restart wiring cannot cost a daemon.
#[cfg(any(not(unix), test))]
pub(crate) fn idle_upgrade_enabled(value: Option<&str>) -> bool {
    matches!(value, Some(v) if v == "1" || v.eq_ignore_ascii_case("true"))
}

#[cfg(not(unix))]
pub(crate) fn idle_upgrade_requested() -> bool {
    let value = std::env::var("FERRYX_DAEMON_IDLE_UPGRADE").ok();
    idle_upgrade_enabled(value.as_deref())
}

/// A successor inherits the wait window so it can outlast the predecessor's instance lock
/// instead of failing fast and leaving the machine without a daemon.
pub(crate) fn successor_lock_wait(value: Option<&str>) -> Option<std::time::Duration> {
    if matches!(value, Some(v) if v == "1" || v.eq_ignore_ascii_case("true")) {
        Some(std::time::Duration::from_secs(15))
    } else {
        None
    }
}

pub(crate) fn successor_wait_from_env() -> Option<std::time::Duration> {
    let value = std::env::var("FERRYX_DAEMON_SUCCESSOR").ok();
    successor_lock_wait(value.as_deref())
}

/// Platform-neutral upgrade admission. Unix keeps its handover/re-exec behavior; a platform
/// without session transfer must never upgrade while sessions are live, because the only
/// alternative is terminating them. Deliberately pure so the invariant is testable without a
/// daemon, a socket, or a PTY.
#[cfg(any(not(unix), test))]
pub(crate) fn upgrade_action(
    live_sessions: usize,
    session_transfer_supported: bool,
) -> UpgradeAction {
    if session_transfer_supported || live_sessions == 0 {
        UpgradeAction::Proceed
    } else {
        UpgradeAction::Refuse { live_sessions }
    }
}

/// Answer of a committed predecessor to a request for a local session it transferred to its
/// successor (todo 8): the successor is that session's only owner.
pub(crate) const SESSION_NOT_OWNED: &str = "SESSION_NOT_OWNED";

/// Typed event name of the warning a decision record emits when its successor identity or its
/// session inventory is unpopulated (plan Phase 4). The absence is deliberate (see
/// `DecisionAccounting`), so the warning reports a record that a reader could misread as "never
/// committed", never a failed handover.
pub(crate) const DECISION_ACCOUNTING_UNPOPULATED: &str = "handover.decision_accounting_unpopulated";

/// True when `message` is the retryable spawn-gate refusal. Only this module produces the
/// token, so the check cannot misclassify another handover failure.
pub(crate) fn is_spawn_gate_busy(message: &str) -> bool {
    message.starts_with(HANDOVER_BUSY)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverStatus {
    Active,
    Prepared,
    Draining,
    Retired,
    /// Entered through the control channel (RetireWhenIdle / Shutdown): no new spawn is accepted
    /// (refused with DAEMON_RETIRING) and the daemon exits once nothing is live, spawning or in
    /// flight. Left only by exit, or by Shutdown's COUNT_CHANGED restoring the prior status.
    Retiring,
    /// Reversible serving gate of a commit (todo 8): no spawn and no new request is admitted
    /// (HANDOVER_BUSY) and public accepts are stopped while in-flight requests drain. Left for
    /// Retired/Draining once the decision is written, or back to Prepared on any failure.
    Committing,
}

impl HandoverStatus {
    pub(crate) fn owner_status(self) -> crate::daemon::control::OwnerStatus {
        use crate::daemon::control::OwnerStatus;
        match self {
            HandoverStatus::Active => OwnerStatus::Active,
            HandoverStatus::Prepared | HandoverStatus::Committing => OwnerStatus::Prepared,
            HandoverStatus::Draining => OwnerStatus::Draining,
            HandoverStatus::Retired => OwnerStatus::Retired,
            HandoverStatus::Retiring => OwnerStatus::Retiring,
        }
    }
}

/// Bounded wait of a committed v5 predecessor for its CommitHandoverOk to be written (after the
/// transferred sessions, revocations and the vault writer were released) before it exits.
pub(crate) const COMMIT_REPLY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// How a candidate resolves its CommitHandover exchange: a confirmed reply, or (when the reply
/// was lost or failed) the predecessor's durable decision record, is the only proof of
/// ownership.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitResolution {
    /// The predecessor's decision is Retired: this candidate is the owner and serves.
    Owner,
    /// Anything else: relinquish, AbortHandover, close the received fds, exit 0.
    Abort,
}

#[cfg(any(unix, test))]
pub(crate) fn resolve_commit(
    reply_confirmed: bool,
    recorded: Option<super::handover_transaction::HandoverState>,
) -> CommitResolution {
    if reply_confirmed || recorded == Some(super::handover_transaction::HandoverState::Retired) {
        CommitResolution::Owner
    } else {
        CommitResolution::Abort
    }
}

/// Faults a test or the QA channel can inject into the predecessor's commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitFault {
    /// The durable decision write fails.
    DecisionWrite,
    /// The CommitHandoverOk reply is dropped before the decision is recorded.
    DropReplyBeforeRecord,
    /// The CommitHandoverOk reply is dropped after the decision is recorded.
    DropReplyAfterRecord,
}

#[cfg(test)]
mod upgrade_action_tests {
    #[cfg(unix)]
    use super::is_v5_ownership_transfer_enabled;
    use super::{idle_upgrade_enabled, successor_lock_wait, upgrade_action, UpgradeAction};

    #[test]
    fn platform_without_session_transfer_must_refuse_while_sessions_are_live() {
        let decision = upgrade_action(3, false);
        assert_eq!(decision, UpgradeAction::Refuse { live_sessions: 3 });
        assert!(!decision.is_proceed());
        assert_eq!(
            upgrade_action(1, false),
            UpgradeAction::Refuse { live_sessions: 1 }
        );
    }

    #[test]
    fn platform_without_session_transfer_may_proceed_when_no_session_is_live() {
        assert!(upgrade_action(0, false).is_proceed());
    }

    #[test]
    fn unix_session_transfer_keeps_proceeding_with_live_sessions() {
        assert!(upgrade_action(7, true).is_proceed());
        assert!(upgrade_action(0, true).is_proceed());
    }

    #[test]
    fn idle_restart_is_opt_in_only() {
        assert!(idle_upgrade_enabled(Some("1")));
        assert!(idle_upgrade_enabled(Some("true")));
        assert!(idle_upgrade_enabled(Some("TRUE")));
        assert!(!idle_upgrade_enabled(None));
        assert!(!idle_upgrade_enabled(Some("0")));
        assert!(!idle_upgrade_enabled(Some("yes")));
    }

    #[test]
    fn only_declared_successors_wait_for_the_instance_lock() {
        assert_eq!(
            successor_lock_wait(Some("1")),
            Some(std::time::Duration::from_secs(15))
        );
        assert_eq!(
            successor_lock_wait(Some("true")),
            Some(std::time::Duration::from_secs(15))
        );
        assert_eq!(successor_lock_wait(None), None);
        assert_eq!(successor_lock_wait(Some("no")), None);
    }

    /// Serializes every test that mutates `FERRYX_HANDOVER_V5`; the process environment is
    /// global, so parallel mutation would make the gate unobservable.
    #[cfg(unix)]
    static V5_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Restores the previous flag value on drop, including while unwinding from a panic.
    #[cfg(unix)]
    struct V5EnvGuard {
        _serialized: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl V5EnvGuard {
        fn set(value: Option<&str>) -> Self {
            let serialized = V5_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var_os("FERRYX_HANDOVER_V5");
            match value {
                Some(value) => std::env::set_var("FERRYX_HANDOVER_V5", value),
                None => std::env::remove_var("FERRYX_HANDOVER_V5"),
            }
            Self {
                _serialized: serialized,
                previous,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for V5EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(previous) => std::env::set_var("FERRYX_HANDOVER_V5", previous),
                None => std::env::remove_var("FERRYX_HANDOVER_V5"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_zero_or_false_opts_out_to_legacy_routing() {
        {
            let _env = V5EnvGuard::set(None);
            assert!(is_v5_ownership_transfer_enabled());
        }
        for opt_out in ["0", "false", "FALSE", "no", ""] {
            let _env = V5EnvGuard::set(Some(opt_out));
            assert!(
                !is_v5_ownership_transfer_enabled(),
                "{opt_out:?} must opt out of v5 ownership transfer"
            );
        }
        for opt_in in ["1", "true", "TRUE", "True"] {
            let _env = V5EnvGuard::set(Some(opt_in));
            assert!(
                is_v5_ownership_transfer_enabled(),
                "{opt_in:?} must enable v5 ownership transfer"
            );
        }
    }
}

/// Whether a handover transfers PTY ownership (v5) instead of only routing through a draining
/// predecessor (v4).
///
/// Default ON on unix. A v5 handover moves the PTY master descriptors to the successor over
/// `SCM_RIGHTS` and retires the predecessor immediately, so a predecessor can never keep
/// serving live sessions on a stale binary. Set `FERRYX_HANDOVER_V5=0` (or any value other than
/// `1`/`true`) to force the legacy v4 routing path, where the predecessor retains its
/// descriptors and retires only once its last session ends.
///
/// The successor inherits the predecessor's environment (`spawn_legacy_handover_daemon` does not
/// `env_clear`) and each generation picks its own commit path from its own environment, so a
/// predecessor and its successor must agree on this flag.
pub fn is_v5_ownership_transfer_enabled() -> bool {
    #[cfg(unix)]
    {
        match std::env::var("FERRYX_HANDOVER_V5") {
            // Default ON: an absent flag means ownership transfer.
            Err(_) => true,
            Ok(value) => value == "1" || value.eq_ignore_ascii_case("true"),
        }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoverV5Metrics {
    pub freeze_duration_ms: u64,
    pub session_count: usize,
    pub fd_count: usize,
    pub rollback_reason: Option<String>,
    pub commit_latency_ms: u64,
    pub predecessor_exit_latency_ms: u64,
    pub writer_pid: u32,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc;
    use std::time::Duration;

    #[tokio::test]
    async fn cancelled_gateway_retains_close_operation_until_it_drains() {
        // Given: the connection and its independently owned close task each retain retirement.
        let root = tempfile::tempdir().expect("private fixture");
        let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
        let terminals = Arc::new(TerminalService::default());
        let connection = manager
            .retain_request(terminals.clone())
            .expect("connection guard");
        let operation = manager
            .retain_request(terminals.clone())
            .expect("operation guard");
        let (finish, finished) = tokio::sync::oneshot::channel();
        let operation_task = tokio::spawn(async move {
            finished.await.expect("release operation");
            drop(operation);
        });
        // When: the HTTP connection is cancelled while durable close work is still live.
        drop(connection);
        manager.check_retirement_if_empty(&terminals);
        // Then: cancellation leaves the independently owned operation retained.
        assert_eq!(*manager.in_flight.lock(), 1);
        finish.send(()).expect("finish operation");
        operation_task.await.expect("operation joined");
        assert_eq!(*manager.in_flight.lock(), 0);
    }

    #[test]
    fn handover_commit_does_not_unlink_the_replacement_listener() {
        // Given: the blocking pool cannot run deferred socket cleanup yet.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("isolated runtime");
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let path = dir.path().join("daemon.sock");
        let old_listener = UnixListener::bind(&path).expect("old canonical listener");
        let manager = HandoverManager::new(path.clone());
        let service = Arc::new(TerminalService::default());
        let (occupied_tx, occupied_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = runtime.spawn_blocking(move || {
            occupied_tx.send(()).expect("notify occupied worker");
            release_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("release occupied worker");
        });
        occupied_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker occupied");

        // When: handover commits and the new owner replaces the canonical socket.
        let _runtime_guard = runtime.enter();
        manager
            .commit_handover_v4(&service)
            .expect("commit handover");
        drop(old_listener);
        if path.exists() {
            fs::remove_file(&path).expect("new owner's stale socket cleanup");
        }
        let replacement = UnixListener::bind(&path).expect("replacement listener");
        release_tx.send(()).expect("release worker");
        runtime.block_on(async {
            worker.await.expect("occupied worker exited");
            tokio::task::spawn_blocking(|| {})
                .await
                .expect("all queued cleanup completed");
        });

        // Then: delayed old-owner work cannot remove the new listener's address.
        assert!(
            UnixStream::connect(&path).is_ok(),
            "old handover cleanup unlinked the replacement canonical listener"
        );
        drop(replacement);
    }

    #[test]
    fn handover_commit_persists_legacy_route_before_releasing_ownership() {
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let canonical = dir.path().join("daemon.sock");
        let legacy = dir.path().join("legacy.sock");
        let _canonical_listener = UnixListener::bind(&canonical).expect("canonical listener");
        let _legacy_listener = UnixListener::bind(&legacy).expect("legacy listener");
        let manager = HandoverManager::new(canonical.clone());
        *manager.status.write() = HandoverStatus::Prepared;
        *manager.legacy_socket_path.write() = Some(legacy.clone());
        let manifest_path = dir.path().join("handover_routes.json");
        let mut committed = manager.subscribe_client_abort();

        manager
            .commit_handover_v4(&Arc::new(TerminalService::default()))
            .expect("commit with persisted route");

        committed.try_recv().expect("clients may reconnect");
        assert!(!canonical.exists());
        assert_eq!(
            HandoverManifest::load_from_path(&manifest_path).routes,
            vec![HandoverRoute {
                legacy_socket_path: legacy,
                sessions: Vec::new(),
            }]
        );
    }

    #[tokio::test]
    async fn handover_v5_commit_retires_immediately_without_routes_or_socket_unlink() {
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let canonical = dir.path().join("daemon.sock");
        let legacy = dir.path().join("legacy.sock");
        let _canonical_listener = UnixListener::bind(&canonical).expect("canonical listener");
        let _legacy_listener = UnixListener::bind(&legacy).expect("legacy listener");
        let manager = HandoverManager::new(canonical.clone());
        *manager.status.write() = HandoverStatus::Prepared;
        *manager.legacy_socket_path.write() = Some(legacy.clone());
        let manifest_path = dir.path().join("handover_routes.json");

        let (retired_tx, retired_rx) = tokio::sync::oneshot::channel();
        let retired_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(retired_tx)));
        manager.set_retirement_action(move || {
            if let Some(tx) = retired_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        });

        manager
            .commit_handover_v5(&Arc::new(TerminalService::default()))
            .expect("commit v5");

        assert_eq!(manager.status(), HandoverStatus::Retired);
        assert!(!manager.is_draining());
        assert!(canonical.exists());
        assert!(!manifest_path.exists());

        let result = tokio::time::timeout(std::time::Duration::from_secs(2), retired_rx)
            .await
            .expect("timeout waiting for immediate retirement action");
        assert!(result.is_ok());
    }

    #[test]
    fn handover_commit_preserves_ownership_when_route_persistence_fails() {
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let canonical = dir.path().join("daemon.sock");
        let _listener = UnixListener::bind(&canonical).expect("canonical listener");
        let manager = HandoverManager::new(canonical.clone());
        *manager.status.write() = HandoverStatus::Prepared;
        *manager.legacy_socket_path.write() = Some(dir.path().join("legacy.sock"));
        let lock_path = dir.path().join("daemon.lock");
        manager.set_lock_files(
            crate::daemon::server::acquire_daemon_locks(None, &lock_path)
                .expect("canonical ownership"),
        );
        fs::write(dir.path().join("handover_routes.json"), b"{broken")
            .expect("corrupt route fixture");
        let mut disconnected = manager.subscribe_client_abort();

        assert!(manager
            .commit_handover_v4(&Arc::new(TerminalService::default()))
            .is_err());

        assert_eq!(manager.status(), HandoverStatus::Prepared);
        assert!(!manager.is_draining());
        assert!(UnixStream::connect(&canonical).is_ok());
        assert!(crate::daemon::server::acquire_daemon_locks(None, &lock_path).is_err());
        assert!(matches!(
            disconnected.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}

/// Live sessions counted by the control channel, split by kind: local PTYs, ssh (remote)
/// sessions and paired sessions, by todo 11's live definition (the same fields
/// TerminalService::describe_live_sessions reports): a local PTY whose reader is still open, an
/// ssh or paired session that is connected. Q12: an exited or disconnected entry never counts.
/// No I/O: the process start time describe_live_sessions also reads is not needed for a count,
/// so this stays safe for the synchronous decisions taken under the status lock.
pub(crate) fn live_session_counts(terminals: &Arc<TerminalService>) -> (u32, u32, u32) {
    use crate::daemon::protocol::{LiveSessionInfo, LiveSessionKind};
    use crate::terminal::{local_live_info, remote_live_info};
    let pty = terminals.pty_manager();
    let mut sessions: Vec<LiveSessionInfo> = pty
        .list_sessions()
        .into_iter()
        .filter_map(|id| {
            let session = pty.get_session(&id)?;
            Some(local_live_info(
                id,
                session.pid(),
                None,
                session.is_reader_finished(),
            ))
        })
        .collect();
    // A keeper-owned session is a live local session: the keeper holds the master, so its reader is
    // open even though this process holds no PTY for it. Counting only the PTY registry here would
    // let a draining predecessor believe it is empty while a session it must keep serving lives.
    #[cfg(unix)]
    if let Some(keeper) = terminals.keeper() {
        use crate::terminal::keeper_start_time_ms;
        sessions.extend(keeper.statuses().into_iter().map(|status| {
            // The keeper reports epoch microseconds; this field is epoch milliseconds.
            local_live_info(
                status.session_id,
                Some(status.pid),
                keeper_start_time_ms(status.process_start_time),
                false,
            )
        }));
    }
    sessions.extend(terminals.remote().list().into_iter().filter_map(|id| {
        let details = terminals.remote().details(&id)?;
        Some(remote_live_info(id, details.state, details.pid))
    }));
    sessions.extend(terminals.paired().list().into_iter().filter_map(|id| {
        let live = terminals.paired().live_state(&id)?;
        Some(LiveSessionInfo::remote(
            LiveSessionKind::Paired,
            id,
            live.remote_pid,
            live.reader_open,
            live.connected,
        ))
    }));
    count_live(&sessions)
}

/// Total live sessions of every kind; Shutdown's confirmation and the retirement predicate use it.
pub(crate) fn live_session_count(terminals: &Arc<TerminalService>) -> u32 {
    let (local, remote, paired) = live_session_counts(terminals);
    local + remote + paired
}

/// Counts (local, ssh, paired) entries by todo 11's live definition.
fn count_live(sessions: &[crate::daemon::protocol::LiveSessionInfo]) -> (u32, u32, u32) {
    use crate::daemon::protocol::LiveSessionKind;
    let mut counts = (0, 0, 0);
    for session in sessions {
        match session.kind {
            LiveSessionKind::Local if session.reader_open => counts.0 += 1,
            LiveSessionKind::Ssh if session.connected => counts.1 += 1,
            LiveSessionKind::Paired if session.connected => counts.2 += 1,
            _ => {}
        }
    }
    counts
}

#[cfg(test)]
mod live_count_tests {
    use super::*;
    use crate::daemon::protocol::{LiveSessionInfo, LiveSessionKind};
    use crate::ssh::bridge::RemotePid;
    use crate::terminal::remote::RemoteConnectionState;
    use crate::terminal::{local_live_info, remote_live_info};

    /// Q12: an exited local PTY (reader finished) and a disconnected or reconnecting ssh/paired
    /// entry never count as live; open local readers and connected remotes do.
    #[test]
    fn exited_and_disconnected_entries_are_not_counted_live() {
        let sessions = vec![
            local_live_info("open".into(), Some(1), None, false),
            local_live_info("exited".into(), Some(2), None, true),
            remote_live_info(
                "ssh-up".into(),
                RemoteConnectionState::Connected,
                Some(RemotePid(3)),
            ),
            remote_live_info(
                "ssh-down".into(),
                RemoteConnectionState::Disconnected,
                Some(RemotePid(4)),
            ),
            remote_live_info(
                "ssh-retry".into(),
                RemoteConnectionState::Reconnecting,
                None,
            ),
            LiveSessionInfo::remote(
                LiveSessionKind::Paired,
                "paired-up".into(),
                None,
                true,
                true,
            ),
            LiveSessionInfo::remote(
                LiveSessionKind::Paired,
                "paired-down".into(),
                None,
                true,
                false,
            ),
        ];
        assert_eq!(count_live(&sessions), (1, 1, 1));
    }

    #[test]
    fn an_empty_service_has_no_live_sessions() {
        assert_eq!(
            live_session_counts(&Arc::new(TerminalService::default())),
            (0, 0, 0)
        );
    }
}

pub(crate) struct RetirementGuard {
    manager: Arc<HandoverManager>,
    terminals: Arc<TerminalService>,
}

/// The public listeners a daemon can hand to its successor (todo 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthorityListenerRole {
    Canonical,
    #[cfg(unix)]
    Control,
    #[cfg(unix)]
    AgentState,
}

impl AuthorityListenerRole {
    fn index(self) -> usize {
        match self {
            Self::Canonical => 0,
            #[cfg(unix)]
            Self::Control => 1,
            #[cfg(unix)]
            Self::AgentState => 2,
        }
    }
}

#[cfg(unix)]
#[derive(Default)]
struct AuthorityListeners {
    canonical: Option<std::os::fd::OwnedFd>,
    control: Option<std::os::fd::OwnedFd>,
    agent_state: Option<std::os::fd::OwnedFd>,
}

#[cfg(unix)]
#[derive(Default)]
struct InheritedListeners {
    control: Option<std::os::unix::net::UnixListener>,
    agent_state: Option<std::os::unix::net::UnixListener>,
}

impl Drop for RetirementGuard {
    fn drop(&mut self) {
        let mut requests = self.manager.in_flight.lock();
        *requests -= 1;
        if *requests == 0 {
            self.manager.in_flight_zero.notify_all();
            self.manager.check_retirement_locked(&self.terminals);
        }
    }
}

pub(crate) struct SpawnOwnerGuard {
    manager: Arc<HandoverManager>,
}

impl Drop for SpawnOwnerGuard {
    fn drop(&mut self) {
        let retiring_and_last = {
            let status = self.manager.status.write();
            let remaining = self.manager.spawn_owners.fetch_sub(1, Ordering::Relaxed) - 1;
            *status == HandoverStatus::Retiring && remaining == 0
        };
        // A Retiring daemon re-evaluates its exit predicate whenever a counter can reach zero.
        if retiring_and_last {
            let terminals = self.manager.retiring_terminals.lock().clone();
            if let Some(terminals) = terminals {
                self.manager.check_retirement_if_empty(&terminals);
            }
        }
    }
}

#[cfg(test)]
mod spawn_owner_tests {
    use super::*;

    /// run-int1 Q08b: a predecessor that committed (here with nothing retained) stops accepting
    /// for good, and its accept loops are told to close their listener copies instead of parking
    /// on a gate that never reopens with the socket still connectable.
    #[tokio::test]
    async fn committed_handover_ends_every_gated_accept_loop() {
        let (_root, manager, terminals, _legacy) = committing_fixture();
        let parked = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.gated_accept(std::future::pending::<()>).await })
        };
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "an open gate keeps accepting");
        let commit = Arc::clone(&manager);
        tokio::task::spawn_blocking(move || commit.commit_handover_v5(&terminals))
            .await
            .unwrap()
            .unwrap();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the accept loop must end once the listeners are handed over")
            .unwrap();
        assert_eq!(ended, None);
        assert_eq!(manager.gated_accept(std::future::pending::<()>).await, None);
    }

    fn committing_fixture() -> (
        tempfile::TempDir,
        Arc<HandoverManager>,
        Arc<TerminalService>,
        PathBuf,
    ) {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
        let legacy = root.path().join("legacy.sock");
        manager.force_prepared_for_test(legacy.clone());
        manager.set_retirement_action(|| {});
        (root, manager, Arc::new(TerminalService::default()), legacy)
    }

    /// A request admitted just before the commit and parked inside its handler keeps the
    /// decision unwritten until it finishes; new requests are refused HANDOVER_BUSY meanwhile.
    #[test]
    fn commit_waits_for_a_barrier_parked_request_before_writing_the_decision() {
        let (_root, manager, terminals, legacy) = committing_fixture();
        let transaction = legacy.with_extension("transaction");
        let parked = Arc::new(std::sync::Barrier::new(2));
        let request = {
            let guard = manager
                .retain_request(terminals.clone())
                .expect("admitted before commit");
            let parked = parked.clone();
            std::thread::spawn(move || {
                parked.wait(); // handler is running
                parked.wait(); // released by the test
                drop(guard);
            })
        };
        parked.wait();
        let (committing_tx, committing) = std::sync::mpsc::channel();
        manager.notify_when_committing(committing_tx);
        let commit = {
            let manager = manager.clone();
            let terminals = terminals.clone();
            std::thread::spawn(move || manager.commit_handover_v5(&terminals))
        };
        committing.recv().expect("gate closed");
        assert_eq!(manager.status(), HandoverStatus::Committing);
        assert!(
            !manager.accept_gate_open(),
            "public accepts must stop while committing"
        );
        assert!(
            !transaction.exists(),
            "decision written while a request was parked"
        );
        let refusal = manager
            .retain_request(terminals.clone())
            .err()
            .expect("new request refused");
        assert!(is_spawn_gate_busy(&refusal), "{refusal}");
        assert!(manager.retain_spawn_owner().is_err());

        parked.wait();
        request.join().unwrap();
        commit
            .join()
            .unwrap()
            .expect("commit after the parked request finished");
        assert!(
            transaction.exists(),
            "decision missing after the parked request finished"
        );
        assert_eq!(manager.status(), HandoverStatus::Retired);
        assert!(!manager.accept_gate_open());
    }

    #[test]
    fn decision_write_failure_reopens_the_gate_and_keeps_serving() {
        let (_root, manager, terminals, legacy) = committing_fixture();
        manager.inject_commit_fault(Some(CommitFault::DecisionWrite));
        let error = manager.commit_handover_v5(&terminals).unwrap_err();
        assert!(error.contains("decision write failed"), "{error}");
        assert_eq!(manager.status(), HandoverStatus::Prepared);
        assert!(
            manager.accept_gate_open(),
            "accepts must resume after a failed commit"
        );
        assert!(!legacy.with_extension("transaction").exists());
        // The predecessor serves new requests again and the candidate can still abort cleanly.
        drop(
            manager
                .retain_request(terminals.clone())
                .expect("serves new requests"),
        );
        manager.abort_handover().expect("candidate abort accepted");
        assert_eq!(manager.status(), HandoverStatus::Active);
        assert_eq!(
            HandoverManager::recorded_decision(&legacy).unwrap(),
            Some(super::super::handover_transaction::HandoverState::Active),
            "the only durable decision is the abort, never Retired"
        );
    }

    /// Lease client double: hands over `fence` and records freezes and thaws.
    struct LeaseDouble {
        fence: Option<u64>,
        frozen: AtomicBool,
        thawed: AtomicBool,
    }

    impl SupervisorLeaseHandover for LeaseDouble {
        fn freeze_for_handover(
            &self,
        ) -> Option<super::super::handover_transaction::SupervisorLeaseTransfer> {
            self.frozen.store(true, Ordering::SeqCst);
            self.fence.map(
                |fence| super::super::handover_transaction::SupervisorLeaseTransfer {
                    machine_id: "rec-a".into(),
                    fence,
                    deadline_unix_ms: 1_800_000_105_000,
                    supervisor_id: "default".into(),
                },
            )
        }

        fn thaw_after_failed_handover(&self) {
            self.thawed.store(true, Ordering::SeqCst);
        }
    }

    fn lease_double(fence: Option<u64>) -> Arc<LeaseDouble> {
        Arc::new(LeaseDouble {
            fence,
            frozen: AtomicBool::new(false),
            thawed: AtomicBool::new(false),
        })
    }

    /// Plan todo 9: the commit decision freezes the lease client and carries its lease to the
    /// successor, which reads it back from the same record.
    #[test]
    fn the_commit_decision_hands_the_supervisor_lease_to_the_successor() {
        let (_root, manager, terminals, legacy) = committing_fixture();
        let lease = lease_double(Some(7));
        manager.set_supervisor_lease(Some(lease.clone()));
        manager.commit_handover_v5(&terminals).expect("commit");
        assert!(
            lease.frozen.load(Ordering::SeqCst),
            "the predecessor stops renewing at commit"
        );
        assert!(!lease.thawed.load(Ordering::SeqCst));
        let handed =
            HandoverManager::recorded_supervisor_lease(&legacy).expect("lease in the record");
        assert_eq!((handed.machine_id.as_str(), handed.fence), ("rec-a", 7));

        let successor = HandoverManager::new(legacy.with_file_name("successor.sock"));
        successor.adopt_recorded_supervisor_lease(&legacy);
        assert_eq!(successor.take_handed_supervisor_lease(), Some(handed));
        assert_eq!(successor.take_handed_supervisor_lease(), None, "taken once");
    }

    /// The conversations travel in the commit record only, and neither a record without them nor
    /// an entry this build cannot read changes the decision.
    #[test]
    fn the_commit_decision_hands_the_learned_conversations_to_the_successor() {
        use super::super::handover_transaction::HandoverState;
        use crate::daemon::agent_state::{AgentState, AgentStateHub};
        use crate::daemon::protocol::{
            AgentProviderSession, AgentProviderSessionKey, AgentStateOrigin,
        };

        let states = Arc::new(AgentStateHub::default());
        states.publish_canonical(AgentState {
            session_id: "s1".into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: Some(AgentProviderSession {
                key: AgentProviderSessionKey::SessionId,
                id: "switched".into(),
                transcript_path: None,
                launcher: None,
            }),
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
        let learned = states.learned_conversations();
        assert_eq!(learned.len(), 1);

        let recorded = HandoverManager::recorded_agent_conversations;
        let (_root, manager, _terminals, legacy) = committing_fixture();
        manager.set_agent_states(Arc::clone(&states));
        manager.abort_handover().expect("abort");
        assert!(recorded(&legacy).is_empty());

        let (_root, manager, terminals, legacy) = committing_fixture();
        manager.set_agent_states(states);
        manager.commit_handover_v5(&terminals).expect("commit");
        assert_eq!(recorded(&legacy), learned);

        let record = legacy.with_extension("transaction");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        let entries = json["agentConversations"].as_array_mut().unwrap();
        entries.push(serde_json::json!({"sessionId": "s2", "providerSession": "unknown"}));
        std::fs::write(&record, json.to_string()).unwrap();
        assert_eq!(recorded(&legacy), learned);
        json.as_object_mut().unwrap().remove("agentConversations");
        std::fs::write(&record, json.to_string()).unwrap();
        assert!(recorded(&legacy).is_empty());
        assert_eq!(
            HandoverManager::recorded_decision(&legacy).unwrap(),
            Some(HandoverState::Retired)
        );
    }

    #[test]
    fn a_failed_decision_write_resumes_renewing_and_an_abort_hands_nothing_over() {
        let (_root, manager, terminals, legacy) = committing_fixture();
        let lease = lease_double(Some(7));
        manager.set_supervisor_lease(Some(lease.clone()));
        // The decision cannot be written: its pending file is already taken.
        std::fs::write(legacy.with_extension("transaction.pending"), b"").unwrap();
        manager.commit_handover_v5(&terminals).unwrap_err();
        assert!(lease.frozen.load(Ordering::SeqCst));
        assert!(
            lease.thawed.load(Ordering::SeqCst),
            "no decision on disk: the predecessor keeps the lease"
        );

        std::fs::remove_file(legacy.with_extension("transaction.pending")).unwrap();
        manager.abort_handover().expect("abort");
        assert_eq!(
            HandoverManager::recorded_supervisor_lease(&legacy),
            None,
            "an abort record carries no lease"
        );
    }

    /// A decision write that fails after taking its pending file removes it again, so the next
    /// decision for the same handover can still be written.
    #[cfg(unix)]
    #[test]
    fn a_failed_decision_write_leaves_no_pending_file_behind() {
        let (_root, manager, terminals, legacy) = committing_fixture();
        // A directory at the decision path makes the rename fail after the pending file exists.
        std::fs::create_dir(legacy.with_extension("transaction")).unwrap();
        manager.commit_handover_v5(&terminals).unwrap_err();
        assert!(
            !legacy.with_extension("transaction.pending").exists(),
            "the pending file must not survive"
        );
        assert_eq!(manager.status(), HandoverStatus::Prepared);

        std::fs::remove_dir(legacy.with_extension("transaction")).unwrap();
        manager
            .abort_handover()
            .expect("a later decision is still writable");
    }

    /// Only a prepared handover commits: an Active daemon has no legacy socket and no decision
    /// record, so a commit there would retire the only owner of every session.
    #[test]
    fn an_unprepared_daemon_refuses_to_commit() {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
        manager.set_retirement_action(|| panic!("an unprepared daemon must not retire"));
        let error = manager
            .commit_handover_v5(&Arc::new(TerminalService::default()))
            .unwrap_err();
        assert!(error.contains("Active"), "{error}");
        assert_eq!(manager.status(), HandoverStatus::Active);
        assert!(manager.accept_gate_open());
    }

    /// A committed predecessor exits only once the handler answering the commit is done with it.
    #[tokio::test]
    async fn a_committed_predecessor_retires_after_the_commit_reply() {
        let (_root, manager, terminals, _legacy) = committing_fixture();
        let (retired_tx, mut retired) = tokio::sync::watch::channel(false);
        manager.set_retirement_action(move || {
            retired_tx.send_replace(true);
        });
        let reply = manager.expect_commit_reply();
        let commit = Arc::clone(&manager);
        tokio::task::spawn_blocking(move || commit.commit_handover_v5(&terminals))
            .await
            .unwrap()
            .unwrap();
        // Held well past the old fixed 100 ms delay: no retirement while the reply is pending.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(500),
                retired.wait_for(|done| *done)
            )
            .await
            .is_err(),
            "retired before the commit reply was written"
        );
        reply.send(()).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            retired.wait_for(|done| *done),
        )
        .await
        .expect("retires once the reply is written")
        .unwrap();
    }

    /// An abort decision never freezes the lease client: the predecessor keeps the hub and
    /// keeps renewing, and nothing needs thawing.
    #[test]
    fn an_abort_decision_leaves_the_lease_client_renewing() {
        let (_root, manager, _terminals, legacy) = committing_fixture();
        let lease = lease_double(Some(7));
        manager.set_supervisor_lease(Some(lease.clone()));
        manager.abort_handover().expect("abort");
        assert_eq!(manager.status(), HandoverStatus::Active);
        assert_eq!(
            HandoverManager::recorded_decision(&legacy).unwrap(),
            Some(super::super::handover_transaction::HandoverState::Active)
        );
        assert!(
            !lease.frozen.load(Ordering::SeqCst),
            "an abort must not stop renewing"
        );
        assert!(!lease.thawed.load(Ordering::SeqCst));
    }

    /// Only a committed (Retired) record hands a lease over, even when an abort record was
    /// written carrying one.
    #[test]
    fn only_a_retired_record_hands_over_its_supervisor_lease() {
        use super::super::handover_transaction::{
            HandoverState, HandoverTransaction, SupervisorLeaseTransfer,
        };
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy.sock");
        let identity = legacy.to_string_lossy().into_owned();
        let lease = SupervisorLeaseTransfer {
            machine_id: "rec-a".into(),
            fence: 7,
            deadline_unix_ms: 1_800_000_105_000,
            supervisor_id: "default".into(),
        };
        let write = |state: HandoverState, rollback_reason: Option<&str>| {
            let mut record =
                HandoverTransaction::new_simple(&identity, &identity, 1, 0, 0, 0, &identity);
            record.state = state;
            record.rollback_reason = rollback_reason.map(str::to_owned);
            record.supervisor_lease = Some(lease.clone());
            std::fs::write(
                legacy.with_extension("transaction"),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        };

        write(HandoverState::Active, Some("predecessor abort decision"));
        assert_eq!(
            HandoverManager::recorded_decision(&legacy).unwrap(),
            Some(HandoverState::Active)
        );
        assert_eq!(
            HandoverManager::recorded_supervisor_lease(&legacy),
            None,
            "an abort hands nothing over"
        );
        let successor = HandoverManager::new(root.path().join("successor.sock"));
        successor.adopt_recorded_supervisor_lease(&legacy);
        assert_eq!(successor.take_handed_supervisor_lease(), None);

        write(HandoverState::Retired, None);
        assert_eq!(
            HandoverManager::recorded_supervisor_lease(&legacy),
            Some(lease)
        );
    }

    /// A failed decision write thaws the frozen lease client only when no record reached the
    /// disk; an unreadable or readable record keeps it frozen.
    #[test]
    fn only_a_missing_record_after_a_failed_decision_write_resumes_renewing() {
        use super::super::handover_transaction::HandoverState;
        assert!(HandoverManager::decision_missing(&Ok(None)));
        assert!(
            !HandoverManager::decision_missing(&Err("unreadable record".into())),
            "it may be the commit"
        );
        assert!(
            !HandoverManager::decision_missing(&Ok(Some(HandoverState::Retired))),
            "the commit landed"
        );
        assert!(!HandoverManager::decision_missing(&Ok(Some(
            HandoverState::Active
        ))));
    }

    fn control_fixture() -> (Arc<HandoverManager>, Arc<TerminalService>) {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(HandoverManager::new(root.path().join("control.sock")));
        (manager, Arc::new(TerminalService::default()))
    }

    #[test]
    fn control_shutdown_with_wrong_count_restores_active() {
        use crate::daemon::control::ShutdownDecision;
        let (manager, terminals) = control_fixture();
        let decision = manager.control_shutdown(&terminals, 1);
        assert_eq!(
            decision,
            ShutdownDecision::CountChanged {
                restore: crate::daemon::control::OwnerStatus::Active,
                live: 0
            }
        );
        assert_eq!(manager.status(), HandoverStatus::Active);
        assert!(!manager.retiring_signalled());
        assert!(manager.retain_spawn_owner().is_ok());
    }

    #[test]
    fn control_shutdown_while_a_spawn_is_parked_answers_spawn_in_flight() {
        use crate::daemon::control::{ShutdownDecision, CODE_SPAWN_IN_FLIGHT};
        let (manager, terminals) = control_fixture();
        let parked = std::sync::Arc::new(std::sync::Barrier::new(2));
        let spawn = {
            let manager = manager.clone();
            let parked = parked.clone();
            std::thread::spawn(move || {
                let guard = manager.retain_spawn_owner().unwrap();
                parked.wait();
                parked.wait();
                drop(guard);
            })
        };
        parked.wait();
        assert_eq!(
            manager.control_shutdown(&terminals, 0),
            ShutdownDecision::Refuse(CODE_SPAWN_IN_FLIGHT)
        );
        assert_eq!(manager.status(), HandoverStatus::Active);
        parked.wait();
        spawn.join().unwrap();
    }

    #[test]
    fn control_shutdown_first_makes_the_next_spawn_daemon_retiring() {
        use crate::daemon::control::{ShutdownDecision, CODE_DAEMON_RETIRING};
        let (manager, terminals) = control_fixture();
        assert_eq!(
            manager.control_shutdown(&terminals, 0),
            ShutdownDecision::Proceed { live: 0 }
        );
        assert_eq!(manager.status(), HandoverStatus::Retiring);
        let refusal = manager.retain_spawn_owner().err().expect("spawn refused");
        assert!(refusal.starts_with(CODE_DAEMON_RETIRING), "{refusal}");
    }

    #[test]
    fn control_shutdown_stale_count_on_retiring_daemon_stays_retiring() {
        use crate::daemon::control::ShutdownDecision;
        let (manager, terminals) = control_fixture();
        manager.control_retire_when_idle(&terminals);
        assert!(matches!(
            manager.control_shutdown(&terminals, 5),
            ShutdownDecision::CountChanged { .. }
        ));
        assert_eq!(manager.status(), HandoverStatus::Retiring);
    }

    #[test]
    fn control_retire_and_shutdown_on_draining_daemon_change_nothing() {
        use crate::daemon::control::{ShutdownDecision, CODE_NOT_ACTIVE_OWNER};
        let (manager, terminals) = control_fixture();
        *manager.status.write() = HandoverStatus::Draining;
        assert_eq!(manager.control_retire_when_idle(&terminals), 0);
        assert_eq!(manager.status(), HandoverStatus::Draining);
        assert_eq!(
            manager.control_shutdown(&terminals, 0),
            ShutdownDecision::Refuse(CODE_NOT_ACTIVE_OWNER)
        );
        assert_eq!(manager.status(), HandoverStatus::Draining);
    }

    #[tokio::test]
    async fn control_retire_when_idle_waits_for_a_parked_spawn() {
        use crate::daemon::control::CODE_DAEMON_RETIRING;
        let (manager, terminals) = control_fixture();
        let parked = std::sync::Arc::new(std::sync::Barrier::new(2));
        let spawn = {
            let manager = manager.clone();
            let parked = parked.clone();
            std::thread::spawn(move || {
                let guard = manager.retain_spawn_owner().unwrap();
                parked.wait();
                parked.wait();
                drop(guard);
            })
        };
        parked.wait();
        assert_eq!(manager.control_retire_when_idle(&terminals), 0);
        assert_eq!(manager.status(), HandoverStatus::Retiring);
        manager.check_retirement_if_empty(&terminals);
        assert!(
            !manager.retiring_signalled(),
            "no exit while a spawn is parked"
        );
        let refusal = manager
            .retain_spawn_owner()
            .err()
            .expect("second spawn refused");
        assert!(refusal.starts_with(CODE_DAEMON_RETIRING), "{refusal}");
        let ready = manager.retiring_ready();
        parked.wait();
        spawn.join().unwrap();
        // The dropped SpawnOwnerGuard re-checked the predicate; notify_one left a permit.
        tokio::time::timeout(std::time::Duration::from_secs(5), ready.notified())
            .await
            .expect("retirement signalled after the parked spawn finished");
        assert!(manager.retiring_signalled());
    }

    #[test]
    fn control_retirement_waits_for_in_flight_request() {
        let (manager, terminals) = control_fixture();
        let request = manager.retain_request(terminals.clone()).unwrap();
        manager.control_retire_when_idle(&terminals);
        manager.check_retirement_if_empty(&terminals);
        assert!(
            !manager.retiring_signalled(),
            "no exit while a response is unflushed"
        );
        drop(request);
        assert!(manager.retiring_signalled());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_split_reliability_handover_private_prepare_after_publication() {
        let root = tempfile::tempdir().unwrap();
        let canonical = root.path().join("private.sock");
        let manager = Arc::new(HandoverManager::new(canonical.clone()));
        let terminals = Arc::new(TerminalService::default());
        let owner = manager.retain_spawn_owner().unwrap();
        // F2-1 (`ecf80277`) made every spawn-gate refusal a typed, retryable busy token that
        // ALSO names the guard, so the bare-token equality this test predates is stale:
        // assert the token and the guard it names, as the F2 contract states.
        let refusal = manager.prepare_handover(&terminals).unwrap_err();
        assert!(is_spawn_gate_busy(&refusal), "{refusal}");
        assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
        assert_eq!(manager.status(), HandoverStatus::Active);
        drop(owner);
        // `prepare_handover` allocates the legacy socket inside the daemon runtime directory
        // (`get_runtime_dir()`), never inside this fixture's canonical socket directory, so the
        // containment target is that runtime directory rather than `root`.
        let runtime_dir = get_runtime_dir();
        fs::create_dir_all(&runtime_dir).expect("daemon runtime directory");
        let (legacy, sessions, listener) = manager.prepare_handover(&terminals).unwrap();
        assert!(
            legacy.starts_with(&runtime_dir),
            "legacy socket {} must live inside the daemon runtime directory {}",
            legacy.display(),
            runtime_dir.display()
        );
        assert!(legacy
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("legacy-")));
        assert!(sessions.is_empty());
        assert!(manager.retain_spawn_owner().is_err());
        manager.abort_handover().unwrap();
        drop(listener);
        assert!(!legacy.exists());
        assert!(manager.retain_spawn_owner().is_ok());
    }

    #[test]
    fn local_split_reliability_handover_prepared_owner_and_abort() {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(HandoverManager::new(root.path().join("private.sock")));
        let owner = manager.retain_spawn_owner().unwrap();
        let terminals = Arc::new(TerminalService::default());
        // F2-1 (`ecf80277`): the refusal is the typed, retryable busy token naming the
        // in-flight spawn, not the bare `HANDOVER_BUSY` this test predates.
        let refusal = manager.commit_handover_v5(&terminals).unwrap_err();
        assert!(is_spawn_gate_busy(&refusal), "{refusal}");
        assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
        drop(owner);
        *manager.status.write() = HandoverStatus::Prepared;
        // The same typed token covers the other guard: a prepared handover refuses a new
        // spawn, and the refusal names the status it is in. (`SpawnOwnerGuard` is not
        // `Debug`, so this matches rather than calling `unwrap_err`.)
        let prepared_refusal = match manager.retain_spawn_owner() {
            Ok(_) => panic!("a prepared handover must not admit a new spawn owner"),
            Err(refusal) => refusal,
        };
        assert!(is_spawn_gate_busy(&prepared_refusal), "{prepared_refusal}");
        assert!(prepared_refusal.contains("Prepared"), "{prepared_refusal}");
        manager.abort_handover().unwrap();
        assert!(manager.retain_spawn_owner().is_ok());
    }

    /// F2 retry contract. A handover blocked by an in-flight spawn is a *retryable* busy
    /// outcome, not a structural failure: while the spawn holds the gate the refusal is the
    /// typed `HANDOVER_BUSY` outcome naming the guard, and the same handover succeeds once
    /// that spawn completes.
    #[cfg(unix)]
    #[test]
    fn a_blocked_handover_reports_busy_and_succeeds_on_retry_after_the_spawn_completes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _runtime_guard = runtime.enter();
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(HandoverManager::new(root.path().join("private.sock")));
        let terminals = Arc::new(TerminalService::default());

        // Given: one in-flight spawn holds the gate for its whole lifecycle.
        let spawn = manager.retain_spawn_owner().expect("spawn claims the gate");

        // When: a handover is prepared while that spawn is still in flight.
        let refusal = match manager.prepare_handover(&terminals) {
            Ok(_) => panic!("a handover must not prepare while a spawn is in flight"),
            Err(refusal) => refusal,
        };

        // Then: the refusal is the retryable spawn-gate outcome, and it names the guard.
        assert!(is_spawn_gate_busy(&refusal), "{refusal}");
        assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
        assert_eq!(manager.status(), HandoverStatus::Active);

        // When: the spawn completes and the caller retries the same handover.
        drop(spawn);
        let runtime_dir = get_runtime_dir();
        fs::create_dir_all(&runtime_dir).expect("daemon runtime directory");
        let (legacy, sessions, listener) = manager
            .prepare_handover(&terminals)
            .expect("the retry succeeds once the spawn has completed");

        // Then: the retry takes the handover instead of reporting busy again.
        assert!(sessions.is_empty());
        assert!(legacy.exists());
        assert_eq!(manager.status(), HandoverStatus::Prepared);
        manager.abort_handover().unwrap();
        drop(listener);
    }

    #[test]
    fn generated_legacy_socket_paths_are_unique_and_parseable_for_predecessor_pid() {
        let pid = std::process::id();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            let path = HandoverManager::generate_legacy_socket_path();
            assert!(
                seen.insert(path.clone()),
                "legacy path {} generated more than once",
                path.display()
            );
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("valid legacy socket file name");
            assert!(file_name.starts_with(&format!("legacy-{pid}-")));
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            {
                assert_eq!(
                    crate::daemon::qa_producers::predecessor_pid_from_legacy_path(&path),
                    Some(pid)
                );
            }
        }
    }
}

type CommitCallbacks = Arc<Mutex<Vec<Box<dyn FnOnce() + Send + 'static>>>>;

/// The supervisor lease client as the handover commit sees it (plan todo 9): frozen at the
/// commit decision, its held lease written into the decision record for the successor.
pub trait SupervisorLeaseHandover: Send + Sync {
    /// Stops every further lease request and returns the held lease, `None` when not held.
    fn freeze_for_handover(&self) -> Option<super::handover_transaction::SupervisorLeaseTransfer>;
    /// The decision was not written: renewing resumes.
    fn thaw_after_failed_handover(&self);
}

pub struct HandoverManager {
    status: Arc<RwLock<HandoverStatus>>,
    /// Duplicates of this daemon's public listening sockets (canonical data, control,
    /// agent-state), kept so a HandoverCandidate can be sent the same sockets (todo 8). Closing
    /// these never unlinks a path or closes the socket the other copies share.
    #[cfg(unix)]
    authority_listeners: Mutex<AuthorityListeners>,
    /// Listeners a committed candidate inherited and has not started serving yet.
    #[cfg(unix)]
    inherited_listeners: Mutex<InheritedListeners>,
    /// Open while this daemon may accept on its public data, control and agent-state
    /// listeners. Closed while a commit is decided (Committing) and permanently once the
    /// decision is Retired, so a retired predecessor never accepts on a socket it handed over.
    accept_gate: tokio::sync::watch::Sender<bool>,
    /// Set once the commit decision is written and the public listeners belong to the
    /// successor. Every accept loop then closes its own listener copy: a draining predecessor
    /// that kept it open left the path connectable with nobody accepting, so after the owner
    /// retired admission saw "lock free, endpoint Silent" and started nothing (run-int1 Q08b).
    listeners_handed_over: tokio::sync::watch::Sender<bool>,
    /// Accepts completed per public listener (canonical, control, agent-state); exposed on the
    /// QA channel so a candidate can prove it accepted nothing before commit.
    accept_counts: [std::sync::atomic::AtomicU64; 3],
    spawn_owners: std::sync::atomic::AtomicUsize,
    legacy_socket_path: Arc<RwLock<Option<PathBuf>>>,
    canonical_lock_files: Arc<Mutex<Option<DaemonLockFiles>>>,
    canonical_socket_path: PathBuf,
    is_draining: Arc<AtomicBool>,
    in_flight: Mutex<usize>,
    /// Signalled whenever in_flight returns to zero; the Committing gate waits on it.
    in_flight_zero: parking_lot::Condvar,
    commit_fault: Mutex<Option<CommitFault>>,
    /// Local sessions this daemon exported to a candidate. After commit they belong to the
    /// successor and every request for one is answered SESSION_NOT_OWNED here.
    transferred_locals: Mutex<std::collections::HashSet<String>>,
    #[cfg(test)]
    committing_hook: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Set by `force_prepared_for_test`: the fixture's commit takes the v5 path whatever
    /// `FERRYX_HANDOVER_V5` the test process inherited.
    #[cfg(all(test, unix))]
    v5_pinned_for_test: AtomicBool,
    /// Test seam: replaces only the OS job start of a RequestUpgrade candidate start.
    #[cfg(all(test, unix))]
    candidate_starter:
        Mutex<Option<Arc<dyn crate::daemon::handover_request::CandidateStarter + Send + Sync>>>,
    retirement_action: RwLock<Arc<dyn Fn() + Send + Sync>>,
    /// Terminal service recorded when the control channel entered Retiring, so a dropping
    /// SpawnOwnerGuard can re-check the exit predicate.
    retiring_terminals: Mutex<Option<Arc<TerminalService>>>,
    /// Raised once a Retiring daemon is empty; the control retirement task waits on it.
    retiring_ready: Arc<tokio::sync::Notify>,
    retiring_signalled: AtomicBool,
    /// Set once a control-v1 Shutdown was accepted: the retirement predicate then ignores the
    /// live sessions the caller confirmed and waits only for in-flight responses.
    shutdown_requested: AtomicBool,
    client_abort_tx: broadcast::Sender<()>,
    commit_notify_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    /// Installed by the request handler that will answer this commit; it resolves once the handler
    /// wrote CommitHandoverOk or gave up (its sender dropped). The v5 retirement waits on it.
    commit_reply: Mutex<Option<oneshot::Receiver<()>>>,
    commit_callbacks: CommitCallbacks,
    /// This daemon's supervisor lease client, frozen and handed over at the commit decision.
    supervisor_lease: RwLock<Option<Arc<dyn SupervisorLeaseHandover>>>,
    /// What this daemon knows about its sessions' agents; the commit decision carries the
    /// conversations it learned.
    agent_states: RwLock<Option<Arc<super::agent_state::AgentStateHub>>>,
    /// The lease a committed predecessor handed this successor, taken by its lease client.
    handed_supervisor_lease: Mutex<Option<super::handover_transaction::SupervisorLeaseTransfer>>,
}

impl HandoverManager {
    pub fn recorded_decision(
        legacy: &std::path::Path,
    ) -> Result<Option<super::handover_transaction::HandoverState>, String> {
        use super::handover_transaction::{HandoverState, HandoverTransaction};
        let bytes = match fs::read(legacy.with_extension("transaction")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let transaction: HandoverTransaction =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if transaction.transfer_id != legacy.to_string_lossy() {
            return Err("Handover transaction identity mismatch".into());
        }
        Ok(match transaction.state {
            HandoverState::Retired => Some(HandoverState::Retired),
            HandoverState::Active if transaction.rollback_reason.is_some() => {
                Some(HandoverState::Active)
            }
            _ => None,
        })
    }

    /// The supervisor lease a predecessor wrote into its committed (Retired) decision record
    /// beside `legacy`; `None` without a record, without a lease, or for an abort decision.
    pub fn recorded_supervisor_lease(
        legacy: &std::path::Path,
    ) -> Option<super::handover_transaction::SupervisorLeaseTransfer> {
        Self::committed_record(legacy)?.supervisor_lease
    }

    /// The agent conversations a predecessor wrote into its committed decision record beside
    /// `legacy`: none from an older predecessor or for an abort decision. An entry this build
    /// cannot read is skipped. Blocking (one small file read).
    pub(crate) fn recorded_agent_conversations(
        legacy: &std::path::Path,
    ) -> Vec<super::agent_state::LearnedConversation> {
        let Some(record) = Self::committed_record(legacy) else {
            return Vec::new();
        };
        record
            .agent_conversations
            .into_iter()
            .filter_map(|entry| {
                serde_json::from_value(entry)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "could not read a handed-over conversation");
                    })
                    .ok()
            })
            .collect()
    }

    /// The decision record beside `legacy`, only when it is a commit.
    fn committed_record(
        legacy: &std::path::Path,
    ) -> Option<super::handover_transaction::HandoverTransaction> {
        use super::handover_transaction::{HandoverState, HandoverTransaction};
        let bytes = fs::read(legacy.with_extension("transaction")).ok()?;
        let transaction: HandoverTransaction = serde_json::from_slice(&bytes).ok()?;
        if transaction.transfer_id != legacy.to_string_lossy()
            || transaction.state != HandoverState::Retired
        {
            return None;
        }
        Some(transaction)
    }

    /// Registers where the commit decision reads the learned agent conversations.
    pub(crate) fn set_agent_states(&self, states: Arc<super::agent_state::AgentStateHub>) {
        *self.agent_states.write() = Some(states);
    }

    /// Registers this daemon's supervisor lease client for the handover commit.
    pub fn set_supervisor_lease(&self, lease: Option<Arc<dyn SupervisorLeaseHandover>>) {
        *self.supervisor_lease.write() = lease;
    }

    /// Successor, after the commit was confirmed: keeps the lease the predecessor recorded
    /// beside `legacy` for this daemon's lease client. Blocking (one small file read).
    pub fn adopt_recorded_supervisor_lease(&self, legacy: &std::path::Path) {
        let lease = Self::recorded_supervisor_lease(legacy);
        if let Some(lease) = &lease {
            tracing::info!(
                fence = lease.fence,
                "supervisor lease handed over by the predecessor"
            );
        }
        *self.handed_supervisor_lease.lock() = lease;
    }

    /// The lease handed over by the predecessor, once.
    pub fn take_handed_supervisor_lease(
        &self,
    ) -> Option<super::handover_transaction::SupervisorLeaseTransfer> {
        self.handed_supervisor_lease.lock().take()
    }

    fn record_decision(&self, committed: bool) -> Result<(), String> {
        use super::handover_transaction::{
            HandoverState, HandoverTransaction, SessionInventoryEntry,
        };
        let Some(legacy) = self.legacy_socket_path.read().clone() else {
            return Ok(());
        };
        if let Some(decision) = Self::recorded_decision(&legacy)? {
            return if decision
                == if committed {
                    HandoverState::Retired
                } else {
                    HandoverState::Active
                } {
                Ok(())
            } else {
                Err("Handover transaction already has the opposite decision".into())
            };
        }
        let identity = legacy.to_string_lossy().into_owned();
        let mut transaction = HandoverTransaction::new_simple(
            &identity,
            &identity,
            std::process::id(),
            0,
            0,
            0,
            &identity,
        );
        // The sessions this decision is about are known here; the successor's identity is not:
        // the candidate never tells the predecessor its pid or epoch, and the transfer frames
        // (not this record) carry what moved. Populate what is real and declare exactly what is
        // not, so a zero `successorPid` is never read as "never committed" and a populated
        // inventory is never declared absent.
        let mut inventory: Vec<String> = self.transferred_locals();
        inventory.sort();
        transaction.session_inventory = inventory
            .into_iter()
            .map(SessionInventoryEntry::pty)
            .collect();
        let accounting = Self::accounting_declaration(&transaction);
        transaction.decision_accounting = accounting;
        transaction.state = if committed {
            HandoverState::Retired
        } else {
            HandoverState::Active
        };
        transaction.rollback_reason = (!committed).then(|| "predecessor abort decision".into());
        if let (Some(field), Some(accounting)) =
            (Self::unpopulated_accounting(&transaction), accounting)
        {
            tracing::warn!(
                event = DECISION_ACCOUNTING_UNPOPULATED,
                field,
                committed,
                accounting = accounting.as_str(),
                sessions = transaction.session_inventory.len(),
                "Handover decision record written with accounting that is unpopulated by construction; a zero successorPid or an empty inventory is not evidence of a missing commit"
            );
        }
        // Read with the serving gate closed: the newest report this daemon answered is in it.
        if let Some(states) = self.agent_states.read().as_ref().filter(|_| committed) {
            transaction.agent_conversations = states
                .learned_conversations()
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(|error| error.to_string())?;
        }
        // The commit decision freezes the lease client (it renewed until here and sends nothing
        // after) and hands its lease to the successor in the same durable record.
        let lease = if committed {
            self.supervisor_lease.read().clone()
        } else {
            None
        };
        transaction.supervisor_lease = lease.as_ref().and_then(|lease| lease.freeze_for_handover());
        let written = Self::write_decision(&legacy, &transaction);
        // Renewing resumes only when no decision reached the disk: a record that landed despite
        // the error is the commit, and the successor renews that lease.
        if written.is_err() && Self::decision_missing(&Self::recorded_decision(&legacy)) {
            if let Some(lease) = &lease {
                lease.thaw_after_failed_handover();
            }
        }
        written
    }

    /// After a failed decision write: true only when no decision is on disk. An unreadable
    /// record may still be a commit the successor reads, so the lease client stays frozen and
    /// its hub stands down at the lease deadline rather than risk two holders of one fence.
    fn decision_missing(
        recorded: &Result<Option<super::handover_transaction::HandoverState>, String>,
    ) -> bool {
        matches!(recorded, Ok(None))
    }

    /// The accounting field a decision record leaves unpopulated by construction, `None` when it
    /// carries every field. This is what the typed warning names, and what keeps "unpopulated"
    /// distinguishable from "not committed".
    pub(crate) fn unpopulated_accounting(
        transaction: &super::handover_transaction::HandoverTransaction,
    ) -> Option<&'static str> {
        if transaction.successor_pid == 0 {
            Some("successorPid")
        } else if transaction.successor_epoch == 0 {
            Some("successorEpoch")
        } else if transaction.session_inventory.is_empty() {
            Some("sessionInventory")
        } else {
            None
        }
    }

    /// The declaration that truthfully describes this record, derived from the record itself: it
    /// names only the fields that are really absent, and `None` when nothing is. A populated
    /// inventory is therefore never declared unused, and a fully accounted record declares nothing.
    pub(crate) fn accounting_declaration(
        transaction: &super::handover_transaction::HandoverTransaction,
    ) -> Option<super::handover_transaction::DecisionAccounting> {
        use super::handover_transaction::DecisionAccounting;
        let identity_unused = transaction.successor_pid == 0 || transaction.successor_epoch == 0;
        match (identity_unused, transaction.session_inventory.is_empty()) {
            (true, false) => Some(DecisionAccounting::SuccessorIdentityUnused),
            (false, true) => Some(DecisionAccounting::SessionInventoryUnused),
            (true, true) => Some(DecisionAccounting::SuccessorIdentityAndInventoryUnused),
            (false, false) => None,
        }
    }

    fn write_decision(
        legacy: &std::path::Path,
        transaction: &super::handover_transaction::HandoverTransaction,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(transaction).map_err(|error| error.to_string())?;
        let path = legacy.with_extension("transaction");
        let temporary = legacy.with_extension("transaction.pending");
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        // From here the pending file is ours: a failure removes it, or every later decision
        // write would fail on create_new and the handover could never be decided again.
        let staged = file
            .write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temporary, &path));
        if let Err(error) = staged {
            let _ = fs::remove_file(&temporary);
            return Err(error.to_string());
        }
        // The rename made the decision visible: the successor reads it from here on. A failed
        // directory fsync only weakens durability across a host crash, so it must not be reported
        // as "no decision" - the caller would resume serving while the successor owns the sessions.
        #[cfg(unix)]
        if let Err(error) = path
            .parent()
            .ok_or_else(|| std::io::Error::other("Missing transaction parent"))
            .and_then(fs::File::open)
            .and_then(|directory| directory.sync_all())
        {
            tracing::warn!(%error, path = %path.display(), "Handover decision is visible but its directory fsync failed");
        }
        Ok(())
    }

    /// The refusal to return while an in-flight spawn owns the handover gate, naming the
    /// guard count so the block is observable.
    ///
    /// Activation cost (deliberate, per F2-2): `retain_spawn_owner` is the only thing that
    /// ever increments `spawn_owners`, so from the first production spawn onward a long
    /// spawn -- notably `spawn_remote` waiting on a relay tunnel -- delays every handover
    /// for its whole duration. That delay is bounded by the spawn, never unbounded: the
    /// gate reopens when that spawn's guard drops, and the refusal is the typed, retryable
    /// `HANDOVER_BUSY` outcome, so a blocked prepare or commit fails cleanly and a retry
    /// after the spawn completes succeeds.
    fn spawn_gate_refusal(&self) -> Option<String> {
        let in_flight = self.spawn_owners.load(Ordering::Relaxed);
        (in_flight != 0).then(|| {
            format!("{HANDOVER_BUSY}: {in_flight} in-flight spawn(s) hold the handover gate")
        })
    }

    pub(crate) fn retain_spawn_owner(self: &Arc<Self>) -> Result<SpawnOwnerGuard, String> {
        let status = self.status.write();
        if *status == HandoverStatus::Retiring {
            return Err(format!(
                "{}: daemon is retiring and does not accept new sessions",
                crate::daemon::control::CODE_DAEMON_RETIRING
            ));
        }
        if *status != HandoverStatus::Active {
            return Err(format!(
                "{HANDOVER_BUSY}: handover is {:?} and does not accept new spawns",
                *status
            ));
        }
        self.spawn_owners.fetch_add(1, Ordering::Relaxed);
        Ok(SpawnOwnerGuard {
            manager: self.clone(),
        })
    }

    pub fn new(canonical_socket_path: PathBuf) -> Self {
        let (client_abort_tx, _) = broadcast::channel(16);
        Self {
            status: Arc::new(RwLock::new(HandoverStatus::Active)),
            #[cfg(unix)]
            authority_listeners: Mutex::new(AuthorityListeners::default()),
            #[cfg(unix)]
            inherited_listeners: Mutex::new(InheritedListeners::default()),
            accept_gate: tokio::sync::watch::channel(true).0,
            listeners_handed_over: tokio::sync::watch::channel(false).0,
            accept_counts: Default::default(),
            spawn_owners: std::sync::atomic::AtomicUsize::new(0),
            legacy_socket_path: Arc::new(RwLock::new(None)),
            canonical_lock_files: Arc::new(Mutex::new(None)),
            canonical_socket_path,
            is_draining: Arc::new(AtomicBool::new(false)),
            in_flight: Mutex::new(0),
            in_flight_zero: parking_lot::Condvar::new(),
            commit_fault: Mutex::new(None),
            transferred_locals: Mutex::new(std::collections::HashSet::new()),
            #[cfg(test)]
            committing_hook: Mutex::new(None),
            #[cfg(all(test, unix))]
            v5_pinned_for_test: AtomicBool::new(false),
            #[cfg(all(test, unix))]
            candidate_starter: Mutex::new(None),
            retirement_action: RwLock::new(Arc::new(|| std::process::exit(0))),
            retiring_terminals: Mutex::new(None),
            retiring_ready: Arc::new(tokio::sync::Notify::new()),
            retiring_signalled: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            client_abort_tx,
            commit_notify_tx: Arc::new(Mutex::new(None)),
            commit_reply: Mutex::new(None),
            commit_callbacks: Arc::new(Mutex::new(Vec::new())),
            supervisor_lease: RwLock::new(None),
            agent_states: RwLock::new(None),
            handed_supervisor_lease: Mutex::new(None),
        }
    }

    /// Override process termination for an in-process handover fixture.
    /// Install before handing over; route cleanup still runs before this action.
    pub fn set_retirement_action(&self, action: impl Fn() + Send + Sync + 'static) {
        *self.retirement_action.write() = Arc::new(action);
    }

    pub fn subscribe_client_abort(&self) -> broadcast::Receiver<()> {
        self.client_abort_tx.subscribe()
    }

    /// A CommitHandover request handler is about to commit and will answer it: a committed v5
    /// predecessor exits only once the returned sender is used or dropped, bounded by
    /// [COMMIT_REPLY_DEADLINE].
    pub(crate) fn expect_commit_reply(&self) -> oneshot::Sender<()> {
        let (sent, reply) = oneshot::channel();
        *self.commit_reply.lock() = Some(reply);
        sent
    }

    pub fn set_commit_notifier(&self, tx: oneshot::Sender<()>) {
        *self.commit_notify_tx.lock() = Some(tx);
    }

    pub fn on_commit<F>(&self, callback: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.commit_callbacks.lock().push(Box::new(callback));
    }

    pub(crate) fn set_lock_files(&self, lock_files: DaemonLockFiles) {
        *self.canonical_lock_files.lock() = Some(lock_files);
    }

    /// Records one public listener this daemon serves, so it can be transferred later.
    #[cfg(unix)]
    pub(crate) fn register_authority_listener(
        &self,
        role: AuthorityListenerRole,
        fd: std::os::fd::RawFd,
    ) -> Result<(), String> {
        let duplicate = crate::daemon::handover_socket::dup_for_authority(fd)
            .map_err(|error| error.to_string())?;
        let mut listeners = self.authority_listeners.lock();
        let slot = match role {
            AuthorityListenerRole::Canonical => &mut listeners.canonical,
            AuthorityListenerRole::Control => &mut listeners.control,
            AuthorityListenerRole::AgentState => &mut listeners.agent_state,
        };
        *slot = Some(duplicate);
        Ok(())
    }

    /// Fresh F_DUPFD_CLOEXEC copies of every authority descriptor, for one send_authority.
    /// The lock copies share this daemon's open file descriptions, so the locks are never free.
    #[cfg(unix)]
    pub(crate) fn authority_sources(
        &self,
    ) -> Result<crate::daemon::handover_socket::AuthoritySources, String> {
        use crate::daemon::handover_socket::{dup_for_authority, AuthoritySources};
        use std::os::fd::AsRawFd;
        let dup = |fd: std::os::fd::RawFd| dup_for_authority(fd).map_err(|error| error.to_string());
        let (persistent, legacy) = self
            .canonical_lock_files
            .lock()
            .as_ref()
            .map(DaemonLockFiles::raw_fds)
            .ok_or("This daemon holds no lock files to transfer")?;
        let listeners = self.authority_listeners.lock();
        let listener = |fd: &Option<std::os::fd::OwnedFd>| {
            fd.as_ref().map(|fd| dup(fd.as_raw_fd())).transpose()
        };
        Ok(AuthoritySources {
            canonical_listener: listener(&listeners.canonical)?,
            legacy_lock: dup(legacy)?,
            persistent_lock: persistent.map(dup).transpose()?,
            control_listener: listener(&listeners.control)?,
            agent_state_listener: listener(&listeners.agent_state)?,
        })
    }

    /// Closes this daemon's kept listener copies (after commit). The sockets stay open and
    /// bound through the successor's copies.
    #[cfg(unix)]
    fn release_authority_listeners(&self) {
        *self.authority_listeners.lock() = AuthorityListeners::default();
    }

    /// A committed candidate parks the control and agent-state listeners it inherited here until
    /// the matching serve path picks them up instead of binding.
    #[cfg(unix)]
    pub(crate) fn stash_inherited_listeners(
        &self,
        control: Option<std::os::unix::net::UnixListener>,
        agent_state: Option<std::os::unix::net::UnixListener>,
    ) {
        let mut inherited = self.inherited_listeners.lock();
        inherited.control = control;
        inherited.agent_state = agent_state;
    }

    #[cfg(unix)]
    pub(crate) fn take_inherited_listener(
        &self,
        role: AuthorityListenerRole,
    ) -> Option<std::os::unix::net::UnixListener> {
        let mut inherited = self.inherited_listeners.lock();
        match role {
            AuthorityListenerRole::Canonical => None,
            AuthorityListenerRole::Control => inherited.control.take(),
            AuthorityListenerRole::AgentState => inherited.agent_state.take(),
        }
    }

    pub fn is_draining(&self) -> bool {
        self.is_draining.load(Ordering::SeqCst)
    }

    /// Arms one commit fault (tests, and the QA channel under local-split-qa).
    #[cfg(any(test, all(feature = "local-split-qa", feature = "native-terminal")))]
    pub(crate) fn inject_commit_fault(&self, fault: Option<CommitFault>) {
        *self.commit_fault.lock() = fault;
    }

    pub(crate) fn commit_fault(&self) -> Option<CommitFault> {
        *self.commit_fault.lock()
    }

    /// Records a local session exported over the handover socket.
    #[cfg(unix)]
    pub(crate) fn note_transferred_local(&self, session_id: &str) {
        self.transferred_locals.lock().insert(session_id.to_owned());
    }

    /// The legacy socket of the handover this daemon prepared, if any.
    pub(crate) fn prepared_legacy_path(&self) -> Option<PathBuf> {
        self.legacy_socket_path.read().clone()
    }

    /// Forgets one exported session whose transfer did not reach the successor.
    #[cfg(unix)]
    pub(crate) fn forget_transferred_local(&self, session_id: &str) {
        self.transferred_locals.lock().remove(session_id);
    }

    /// Forgets the exported set after an abort: the sessions are this daemon's again.
    pub(crate) fn clear_transferred_locals(&self) {
        self.transferred_locals.lock().clear();
    }

    pub(crate) fn transferred_locals(&self) -> Vec<String> {
        self.transferred_locals.lock().iter().cloned().collect()
    }

    /// True once a committed decision handed session_id to the successor.
    pub(crate) fn session_not_owned(&self, session_id: &str) -> bool {
        matches!(
            self.status(),
            HandoverStatus::Draining | HandoverStatus::Retired
        ) && self.transferred_locals.lock().contains(session_id)
    }

    /// The route manifest beside this generation's legacy socket (the runtime directory in
    /// production, where get_manifest_path also points).
    fn manifest_path_for(legacy: &std::path::Path) -> PathBuf {
        legacy.with_file_name("handover_routes.json")
    }

    /// Test fixture: a manager that has prepared a handover on legacy. On Unix its commit is the
    /// v5 ownership transfer even when the test process inherited `FERRYX_HANDOVER_V5=0`, e.g.
    /// from a Ferryx pane whose daemon runs with it; v4 tests call `commit_handover_v4` directly.
    #[cfg(test)]
    pub(crate) fn force_prepared_for_test(&self, legacy: PathBuf) {
        #[cfg(unix)]
        self.v5_pinned_for_test.store(true, Ordering::SeqCst);
        *self.legacy_socket_path.write() = Some(legacy);
        *self.status.write() = HandoverStatus::Prepared;
    }

    /// Test fixture: a manager whose handover committed, so it drains and refuses new spawns.
    #[cfg(test)]
    pub(crate) fn force_draining_for_test(&self) {
        *self.status.write() = HandoverStatus::Draining;
        self.is_draining.store(true, Ordering::SeqCst);
    }

    /// Test hook: signalled once the Committing gate is closed.
    #[cfg(test)]
    pub(crate) fn notify_when_committing(&self, hook: std::sync::mpsc::Sender<()>) {
        *self.committing_hook.lock() = Some(hook);
    }

    /// Test hook: RequestUpgrade starts its candidate through this starter instead of the OS
    /// supervisor; the request write, its authorization and the admission lock stay real.
    #[cfg(all(test, unix))]
    pub(crate) fn set_candidate_starter(
        &self,
        starter: Arc<dyn crate::daemon::handover_request::CandidateStarter + Send + Sync>,
    ) {
        *self.candidate_starter.lock() = Some(starter);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn candidate_starter(
        &self,
    ) -> Option<Arc<dyn crate::daemon::handover_request::CandidateStarter + Send + Sync>> {
        self.candidate_starter.lock().clone()
    }

    /// Waits until no request holds a RetirementGuard, up to deadline. True when drained.
    fn wait_in_flight_drained(&self, deadline: std::time::Duration) -> bool {
        let until = std::time::Instant::now() + deadline;
        let mut requests = self.in_flight.lock();
        while *requests != 0 {
            if self
                .in_flight_zero
                .wait_until(&mut requests, until)
                .timed_out()
            {
                return *requests == 0;
            }
        }
        true
    }

    /// Closes the reversible serving gate: Committing, accepts stopped. Returns the prior status.
    fn close_commit_gate(&self) -> Result<HandoverStatus, String> {
        let mut status = self.status.write();
        if let Some(refusal) = self.spawn_gate_refusal() {
            return Err(refusal);
        }
        let prior = *status;
        // Only a prepared handover commits: an Active daemon has no legacy socket, so a commit
        // there would record no decision and retire the only owner of every session.
        if prior != HandoverStatus::Prepared || self.legacy_socket_path.read().is_none() {
            return Err(format!("Cannot commit v5 handover in state {prior:?}"));
        }
        *status = HandoverStatus::Committing;
        drop(status);
        self.set_accept_gate(false);
        #[cfg(test)]
        if let Some(hook) = self.committing_hook.lock().take() {
            let _ = hook.send(());
        }
        Ok(prior)
    }

    /// Reopens the gate after a failed commit: status back to Prepared, accepts resume.
    fn reopen_commit_gate(&self) {
        let mut status = self.status.write();
        if *status == HandoverStatus::Committing {
            *status = HandoverStatus::Prepared;
        }
        drop(status);
        self.set_accept_gate(true);
    }

    fn set_accept_gate(&self, open: bool) {
        self.accept_gate.send_replace(open);
    }

    pub(crate) fn accept_gate_open(&self) -> bool {
        *self.accept_gate.borrow()
    }

    /// Resolves once public accepts are allowed.
    ///
    /// wait_for fails only when the watch sender is dropped. The sender is the accept_gate field
    /// of this HandoverManager, which &self keeps alive for the whole call, so that cannot happen.
    pub(crate) async fn wait_accept_open(&self) {
        let mut gate = self.accept_gate.subscribe();
        gate.wait_for(|open| *open)
            .await
            .expect("accept gate sender lives in HandoverManager");
    }

    /// Resolves once public accepts are stopped. Cannot fail for the reason given above.
    pub(crate) async fn wait_accept_closed(&self) {
        let mut gate = self.accept_gate.subscribe();
        gate.wait_for(|open| !*open)
            .await
            .expect("accept gate sender lives in HandoverManager");
    }

    /// The next accept on a public listener under the accept gate: Some while this daemon may
    /// serve, None once its listeners were handed to a successor (the caller then drops its
    /// listener). While the gate is closed for a commit the call waits for either outcome.
    pub(crate) async fn gated_accept<T, F>(&self, mut accept: impl FnMut() -> F) -> Option<T>
    where
        F: std::future::Future<Output = T>,
    {
        loop {
            if *self.listeners_handed_over.borrow() {
                return None;
            }
            if !self.accept_gate_open() {
                let mut handed_over = self.listeners_handed_over.subscribe();
                tokio::select! {
                    () = self.wait_accept_open() => {}
                    _ = handed_over.wait_for(|done| *done) => {}
                }
                continue;
            }
            tokio::select! {
                accepted = accept() => return Some(accepted),
                () = self.wait_accept_closed() => {}
            }
        }
    }

    /// True while this daemon still holds its daemon lock files: it is the owner, so the public
    /// endpoint files on disk were published by it (only a lock holder publishes them).
    pub(crate) fn holds_lock_files(&self) -> bool {
        self.canonical_lock_files.lock().is_some()
    }

    pub(crate) fn note_accept(&self, role: AuthorityListenerRole) {
        self.accept_counts[role.index()].fetch_add(1, Ordering::SeqCst);
    }

    /// Accepts on one adopted listener; read by the QA producers' authority receipt.
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    pub(crate) fn accept_count(&self, role: AuthorityListenerRole) -> u64 {
        self.accept_counts[role.index()].load(Ordering::SeqCst)
    }

    pub fn status(&self) -> HandoverStatus {
        *self.status.read()
    }

    /// Control-v1 RetireWhenIdle, decided under the status write lock. Returns the live count.
    /// Active (with or without spawns in flight) becomes Retiring; every other status is left
    /// unchanged. The caller re-checks the exit predicate after its response is flushed.
    pub(crate) fn control_retire_when_idle(&self, terminals: &Arc<TerminalService>) -> u32 {
        use crate::daemon::control::{decide_retire_when_idle, RetireDecision};
        let mut status = self.status.write();
        if decide_retire_when_idle(status.owner_status()) == RetireDecision::EnterRetiring {
            *self.retiring_terminals.lock() = Some(terminals.clone());
            *status = HandoverStatus::Retiring;
        }
        live_session_count(terminals)
    }

    /// Control-v1 Shutdown, decided atomically under the status write lock that every session
    /// creation passes through (retain_spawn_owner). On Proceed the status stays Retiring and the
    /// caller writes the marker, shuts down gracefully and exits 0.
    pub(crate) fn control_shutdown(
        &self,
        terminals: &Arc<TerminalService>,
        confirm_live_sessions: u32,
    ) -> crate::daemon::control::ShutdownDecision {
        use crate::daemon::control::{decide_shutdown, OwnerStatus, ShutdownDecision};
        let mut status = self.status.write();
        let prior = *status;
        if matches!(
            prior.owner_status(),
            OwnerStatus::Active | OwnerStatus::Retiring
        ) && self.spawn_owners.load(Ordering::Relaxed) == 0
        {
            // Close the spawn gate before counting so no session can appear after the count.
            *status = HandoverStatus::Retiring;
        }
        let decision = decide_shutdown(
            prior.owner_status(),
            self.spawn_owners.load(Ordering::Relaxed),
            live_session_count(terminals),
            confirm_live_sessions,
        );
        if let ShutdownDecision::CountChanged { .. } = decision {
            *status = prior;
        }
        decision
    }

    /// Wakes the control retirement task once a Retiring daemon is empty.
    pub(crate) fn retiring_ready(&self) -> Arc<tokio::sync::Notify> {
        self.retiring_ready.clone()
    }

    #[cfg(test)]
    pub(crate) fn retiring_signalled(&self) -> bool {
        self.retiring_signalled.load(Ordering::SeqCst)
    }

    /// Records an accepted control-v1 Shutdown. Call it after the Shutdown response is flushed
    /// and before that handler's RetirementGuard drops: the guard drop (or the last other
    /// in-flight request) then signals the single retirement task, which exits exactly once.
    pub(crate) fn mark_control_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
    }

    pub(crate) fn control_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::SeqCst)
    }

    /// Runs the installed retirement action (process exit 0 outside fixtures).
    pub(crate) fn run_retirement_action(&self) {
        let action = self.retirement_action.read().clone();
        action();
    }

    pub fn generate_legacy_socket_path() -> PathBuf {
        let runtime_dir = get_runtime_dir();
        let pid = std::process::id();
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let disambiguator = if seq == 0 {
            format!("{timestamp}")
        } else {
            format!("{timestamp}-{seq}")
        };
        #[cfg(unix)]
        {
            runtime_dir.join(format!("legacy-{pid}-{disambiguator}.sock"))
        }
        #[cfg(not(unix))]
        {
            runtime_dir.join(format!("legacy-{pid}-{disambiguator}.port"))
        }
    }

    #[cfg(unix)]
    pub fn prepare_handover(
        &self,
        terminal_service: &Arc<TerminalService>,
    ) -> Result<(PathBuf, Vec<String>, tokio::net::UnixListener), String> {
        let mut status_guard = self.status.write();
        if let Some(refusal) = self.spawn_gate_refusal() {
            return Err(refusal);
        }
        if *status_guard != HandoverStatus::Active {
            return Err(format!(
                "Cannot prepare handover in state {:?}",
                *status_guard
            ));
        }

        let legacy_path = Self::generate_legacy_socket_path();
        let _ = fs::remove_file(&legacy_path);

        let listener = tokio::net::UnixListener::bind(&legacy_path).map_err(|e| {
            format!(
                "Failed to bind legacy UDS socket at {}: {e}",
                legacy_path.display()
            )
        })?;

        if let Err(e) = fs::set_permissions(&legacy_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&legacy_path);
            return Err(format!("Failed to secure legacy socket: {e}"));
        }

        *self.legacy_socket_path.write() = Some(legacy_path.clone());
        *status_guard = HandoverStatus::Prepared;

        let active_sessions = terminal_service.list_sessions();
        Ok((legacy_path, active_sessions, listener))
    }

    #[cfg(not(unix))]
    pub fn prepare_handover(
        &self,
        _terminal_service: &Arc<TerminalService>,
    ) -> Result<(PathBuf, Vec<String>, tokio::net::TcpListener), String> {
        Err("Handover unsupported on Windows".to_string())
    }

    pub fn commit_handover(&self, terminal_service: &Arc<TerminalService>) -> Result<(), String> {
        #[cfg(all(test, unix))]
        if self.v5_pinned_for_test.load(Ordering::SeqCst) {
            return self.commit_handover_v5(terminal_service);
        }
        if is_v5_ownership_transfer_enabled() {
            return self.commit_handover_v5(terminal_service);
        }
        self.commit_handover_v4(terminal_service)
    }

    /// Legacy v4 commit: persist a durable route to this daemon's private socket and keep serving
    /// the live sessions behind it while draining. The predecessor keeps every PTY master
    /// descriptor, so it retires only once its last session ends (`check_retirement_if_empty`).
    pub fn commit_handover_v4(
        &self,
        terminal_service: &Arc<TerminalService>,
    ) -> Result<(), String> {
        let mut status_guard = self.status.write();
        if let Some(refusal) = self.spawn_gate_refusal() {
            return Err(refusal);
        }
        if *status_guard != HandoverStatus::Prepared && *status_guard != HandoverStatus::Active {
            return Err(format!(
                "Cannot commit handover in state {:?}",
                *status_guard
            ));
        }

        if let Some(legacy_path) = self.legacy_socket_path.read().clone() {
            let manifest_path = self
                .canonical_socket_path
                .with_file_name("handover_routes.json");
            HandoverManifest::update_at_path(&manifest_path, |manifest| {
                manifest.add_or_update_route(HandoverRoute {
                    legacy_socket_path: legacy_path,
                    sessions: terminal_service.list_sessions(),
                });
            })
            .map_err(|error| format!("Failed to persist handover route: {error}"))?;
        }

        self.record_decision(true)?;
        match fs::remove_file(&self.canonical_socket_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Failed to remove old canonical socket: {error}")),
        }
        let _dropped_locks = self.canonical_lock_files.lock().take();

        // Run any registered on_commit callbacks (e.g. stopping remote gateway and clearing active selection)
        let callbacks = std::mem::take(&mut *self.commit_callbacks.lock());
        for cb in callbacks {
            cb();
        }

        // Abort all existing client connections on the old canonical listener
        // so GUI DaemonClient immediately reconnects to the new canonical socket
        let _ = self.client_abort_tx.send(());

        *status_guard = HandoverStatus::Draining;
        self.is_draining.store(true, Ordering::SeqCst);

        // Notify upgrade spawner if waiting
        if let Some(tx) = self.commit_notify_tx.lock().take() {
            let _ = tx.send(());
        }

        Ok(())
    }

    pub fn commit_handover_v5(
        &self,
        _terminal_service: &Arc<TerminalService>,
    ) -> Result<(), String> {
        // The commit point is the durable decision record. It is written only with the serving
        // gate closed and every in-flight request finished; any failure before it reopens the
        // gate, so the predecessor keeps serving and the candidate aborts.
        self.close_commit_gate()?;
        if !self.wait_in_flight_drained(COMMIT_DRAIN_DEADLINE) {
            self.reopen_commit_gate();
            return Err(format!(
                "{HANDOVER_BUSY}: in-flight requests did not finish within {COMMIT_DRAIN_DEADLINE:?}"
            ));
        }
        let mut status_guard = self.status.write();
        if *status_guard != HandoverStatus::Committing {
            let observed = *status_guard;
            drop(status_guard);
            self.reopen_commit_gate();
            return Err(format!("Commit gate was left in state {observed:?}"));
        }
        // PTYs this daemon reads directly go back to the keeper before the decision, so the
        // successor can acquire them; a reader that does not stop in time is fenced by the keeper.
        // Every failure below hands them back to the readers with `resume_direct_readers`.
        #[cfg(unix)]
        let keeper = _terminal_service.keeper();
        #[cfg(unix)]
        if let Some(keeper) = &keeper {
            if !keeper.release_direct_readers() {
                tracing::warn!("a direct PTY reader did not stop before the handover commit");
            }
        }
        let resume_direct_readers = || {
            #[cfg(unix)]
            if let Some(keeper) = &keeper {
                keeper.resume_direct_readers();
            }
        };
        // SSH and paired sessions are never moved (GAP-10): they stay with this daemon, which
        // keeps serving them on its legacy socket. Their direct route is written before the
        // decision, with the gate closed, so the successor adopts it at startup and restores no
        // controller for them. Routes of older generations are left untouched.
        let retained: Vec<String> = _terminal_service
            .remote()
            .list()
            .into_iter()
            .chain(_terminal_service.paired().list())
            .collect();
        if !retained.is_empty() {
            let legacy = self.legacy_socket_path.read().clone();
            let route = legacy
                .ok_or_else(|| "Retained sessions need a legacy socket".to_string())
                .and_then(|legacy_socket_path| {
                    HandoverManifest::update_at_path(
                        &Self::manifest_path_for(&legacy_socket_path),
                        |manifest| {
                            manifest.add_or_update_route(HandoverRoute {
                                legacy_socket_path,
                                sessions: retained.clone(),
                            });
                        },
                    )
                    .map(|_| ())
                    .map_err(|error| {
                        format!("Failed to persist the retained-session route: {error}")
                    })
                });
            if let Err(error) = route {
                drop(status_guard);
                resume_direct_readers();
                self.reopen_commit_gate();
                return Err(error);
            }
        }
        let decision = if self.commit_fault() == Some(CommitFault::DecisionWrite) {
            Err("Injected decision write failure".to_string())
        } else {
            self.record_decision(true)
        };
        if let Err(error) = decision {
            drop(status_guard);
            resume_direct_readers();
            self.reopen_commit_gate();
            return Err(format!("Handover decision write failed: {error}"));
        }
        if let Some(locks) = self.canonical_lock_files.lock().take() {
            let _ = locks.detach_without_unlock();
        }
        #[cfg(unix)]
        self.release_authority_listeners();
        self.set_accept_gate(false);
        self.listeners_handed_over.send_replace(true);

        let callbacks = std::mem::take(&mut *self.commit_callbacks.lock());
        for cb in callbacks {
            cb();
        }

        let _ = self.client_abort_tx.send(());

        if let Some(tx) = self.commit_notify_tx.lock().take() {
            let _ = tx.send(());
        }

        if !retained.is_empty() {
            // The durable decision stays Retired; the process keeps serving only its retained
            // sessions and exits through check_retirement_if_empty once the last one closes.
            *status_guard = HandoverStatus::Draining;
            self.is_draining.store(true, Ordering::SeqCst);
            tracing::info!(
                retained = retained.len(),
                "Committed handover; draining the retained SSH/paired sessions on the legacy socket"
            );
            drop(status_guard);
            self.check_retirement_if_empty(_terminal_service);
            return Ok(());
        }

        *status_guard = HandoverStatus::Retired;
        self.is_draining.store(false, Ordering::SeqCst);

        let legacy_path = self.legacy_socket_path.write().take();
        let retirement_action = self.retirement_action.read().clone();
        // A handler answering this commit still has to release the transferred sessions and the
        // vault writer lock and write CommitHandoverOk; exiting on a fixed delay cut that short.
        let reply = self.commit_reply.lock().take();
        if tokio::runtime::Handle::try_current().is_ok() {
            ferryx_foundation::task::spawn(async move {
                if let Some(reply) = reply {
                    if tokio::time::timeout(COMMIT_REPLY_DEADLINE, reply)
                        .await
                        .is_err()
                    {
                        tracing::warn!("CommitHandoverOk was not written within {COMMIT_REPLY_DEADLINE:?}; retiring anyway");
                    }
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if let Some(path) = legacy_path {
                    let _ = fs::remove_file(&path);
                }
                // Claims the commit answer did not wait for are given back before the exit.
                crate::hub_runtime::settle_cron_before_exit().await;
                tracing::info!("Predecessor daemon completed v5 session ownership transfer and retired immediately.");
                retirement_action();
            });
        } else {
            if let Some(path) = legacy_path {
                let _ = fs::remove_file(&path);
            }
            tracing::info!("Predecessor daemon completed v5 session ownership transfer and retired immediately.");
            retirement_action();
        }

        Ok(())
    }

    pub fn abort_handover(&self) -> Result<(), String> {
        let mut status_guard = self.status.write();
        if *status_guard != HandoverStatus::Prepared {
            return Err(format!(
                "Cannot abort handover in state {:?}",
                *status_guard
            ));
        }

        self.record_decision(false)?;
        if let Some(path) = self.legacy_socket_path.write().take() {
            let _ = fs::remove_file(&path);
        }

        *status_guard = HandoverStatus::Active;
        Ok(())
    }

    pub(crate) fn retain_request(
        self: &Arc<Self>,
        terminals: Arc<TerminalService>,
    ) -> Result<RetirementGuard, String> {
        let mut requests = self.in_flight.lock();
        match self.status() {
            HandoverStatus::Retired => return Err("HOST_UNAVAILABLE".into()),
            HandoverStatus::Committing => {
                return Err(format!("{HANDOVER_BUSY}: handover is committing"));
            }
            _ => {}
        }
        *requests = requests.checked_add(1).ok_or("CAPACITY_EXCEEDED")?;
        Ok(RetirementGuard {
            manager: self.clone(),
            terminals,
        })
    }

    pub fn check_retirement_if_empty(&self, terminal_service: &Arc<TerminalService>) {
        let requests = self.in_flight.lock();
        if *requests == 0 {
            self.check_retirement_locked(terminal_service);
        }
    }

    fn check_retirement_locked(&self, terminal_service: &Arc<TerminalService>) {
        let recovering_ssh = terminal_service
            .remote()
            .list()
            .iter()
            .any(|id| terminal_service.remote().keeps_predecessor_alive(id))
            || terminal_service.paired().list().iter().any(|id| {
                terminal_service
                    .paired()
                    .live_state(id)
                    .is_some_and(|live| live.reader_open)
            });
        {
            let status = self.status.write();
            if *status == HandoverStatus::Retiring {
                // After an accepted Shutdown the confirmed sessions end with the process, so only
                // spawns and in-flight responses keep it alive.
                let live = if self.shutdown_requested.load(Ordering::SeqCst) {
                    0
                } else {
                    (live_session_count(terminal_service) as usize).max(usize::from(recovering_ssh))
                };
                if crate::daemon::control::retirement_ready(
                    status.owner_status(),
                    live,
                    self.spawn_owners.load(Ordering::Relaxed),
                    0,
                ) && !self.retiring_signalled.swap(true, Ordering::SeqCst)
                {
                    // notify_one stores a permit, so a task that starts waiting later still wakes.
                    self.retiring_ready.notify_one();
                }
                return;
            }
        }
        if self.is_draining() && live_session_count(terminal_service) == 0 && !recovering_ssh {
            self.retire();
        }
    }

    pub fn retire(&self) {
        *self.status.write() = HandoverStatus::Retired;
        self.is_draining.store(false, Ordering::SeqCst);
        self.set_accept_gate(false);
        let legacy_path = self.legacy_socket_path.write().take();
        let retirement_action = self.retirement_action.read().clone();
        ferryx_foundation::task::spawn(async move {
            let cleanup = ferryx_foundation::blocking::run_blocking(move || {
                if let Some(path) = legacy_path {
                    fs::remove_file(&path).map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(format!(
                            "Legacy socket cleanup failed: {error}"
                        ))
                    })?;
                    HandoverManifest::update_at_path(&Self::manifest_path_for(&path), |manifest| {
                        manifest.remove_route(&path);
                    })
                    .map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(format!(
                            "Legacy route cleanup failed: {error}"
                        ))
                    })?;
                }
                Ok(())
            })
            .await;
            if let Err(error) = cleanup {
                tracing::warn!(%error, "Failed to clean up retired daemon route");
            }
            // Cron jobs it started before the commit went on beside its sessions; they end here.
            crate::hub_runtime::settle_cron_before_exit().await;
            tracing::info!("Old daemon drained all active sessions and is retiring cleanly.");
            retirement_action();
        });
    }

    /// Resolves whether a retiring macOS daemon predecessor should enter
    /// `Reaper` mode to preserve TCC responsibility lineage for remaining local
    /// child processes, leaving `legacy-*.transaction` files untouched.
    pub fn should_enter_reaper(
        &self,
        tcc_identity: &crate::daemon::runtime_stage::MacosTccIdentity,
        local_child_count: usize,
    ) -> bool {
        crate::daemon::reaper::ReaperPolicy::should_enter_reaper(tcc_identity, local_child_count)
    }

    /// Atomically creates `handover.inprogress` inside `runtime_dir` so a stuck
    /// handover (> 20s) can be claimed by a single `daemon::rescue` caller.
    pub fn mark_handover_in_progress(
        &self,
        runtime_dir: &std::path::Path,
    ) -> std::io::Result<PathBuf> {
        let marker = crate::daemon::rescue::handover_marker_path(runtime_dir);
        crate::daemon::rescue::create_handover_marker(&marker)?;
        Ok(marker)
    }

    /// Clears `handover.inprogress` inside `runtime_dir` once handover completes or aborts.
    pub fn clear_handover_in_progress(
        &self,
        runtime_dir: &std::path::Path,
    ) -> std::io::Result<bool> {
        let marker = crate::daemon::rescue::handover_marker_path(runtime_dir);
        crate::daemon::rescue::remove_handover_marker(&marker)
    }
}
