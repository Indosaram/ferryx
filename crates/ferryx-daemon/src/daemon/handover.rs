use crate::daemon::instance_lock::DaemonLockFiles;
use crate::daemon::manifest::{HandoverManifest, HandoverRoute};
use crate::daemon::pane_continuity::store::PaneContinuityStore;
use crate::terminal::TerminalService;
pub use ferryx_daemon_client::daemon::handover::SupervisorLeaseHandover;
pub(crate) use ferryx_daemon_client::daemon::handover::COMMIT_DRAIN_DEADLINE;
pub use ferryx_daemon_client::daemon::handover::HANDOVER_BUSY;
use ferryx_foundation::runtime_paths::get_runtime_dir;
use parking_lot::{Mutex, RwLock};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot};

#[cfg(any(not(unix), feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeAction {
    /// Session-preserving handover or an idle re-exec may proceed.
    Proceed,
    /// The platform cannot upgrade without ending live sessions.
    Refuse { live_sessions: usize },
}

#[cfg(feature = "test-support")]
impl UpgradeAction {
    pub fn is_proceed(self) -> bool {
        matches!(self, Self::Proceed)
    }
}

/// Opt-in gate for the non-unix idle restart. Default OFF: without it the platform keeps the
/// refusal-only behavior, so a defect in the Windows-only restart wiring cannot cost a daemon.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn idle_upgrade_enabled(value: Option<&str>) -> bool {
    matches!(value, Some(v) if v == "1" || v.eq_ignore_ascii_case("true"))
}

#[cfg(not(unix))]
pub(crate) fn idle_upgrade_requested() -> bool {
    let value = std::env::var("FERRYX_DAEMON_IDLE_UPGRADE").ok();
    idle_upgrade_enabled(value.as_deref())
}

/// A successor inherits the wait window so it can outlast the predecessor's instance lock
/// instead of failing fast and leaving the machine without a daemon.
pub fn successor_lock_wait(value: Option<&str>) -> Option<std::time::Duration> {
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
#[cfg(any(not(unix), feature = "test-support"))]
pub fn upgrade_action(live_sessions: usize, session_transfer_supported: bool) -> UpgradeAction {
    if session_transfer_supported || live_sessions == 0 {
        UpgradeAction::Proceed
    } else {
        UpgradeAction::Refuse { live_sessions }
    }
}

/// Answer of a committed predecessor to a request for a local session it transferred to its
/// successor (todo 8): the successor is that session's only owner.
pub const SESSION_NOT_OWNED: &str = "SESSION_NOT_OWNED";

/// Typed event name of the warning a decision record emits when its successor identity or its
/// session inventory is unpopulated (plan Phase 4). The absence is deliberate (see
/// `DecisionAccounting`), so the warning reports a record that a reader could misread as "never
/// committed", never a failed handover.
pub(crate) const DECISION_ACCOUNTING_UNPOPULATED: &str = "handover.decision_accounting_unpopulated";

/// True when `message` is the retryable spawn-gate refusal. Only this module produces the
/// token, so the check cannot misclassify another handover failure.
pub fn is_spawn_gate_busy(message: &str) -> bool {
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
#[cfg(any(unix, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitResolution {
    /// The predecessor's decision is Retired: this candidate is the owner and serves.
    Owner,
    /// Anything else: relinquish, AbortHandover, close the received fds, exit 0.
    Abort,
}

#[cfg(any(unix, feature = "test-support"))]
pub fn resolve_commit(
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
pub enum CommitFault {
    /// The durable decision write fails.
    DecisionWrite,
    /// The CommitHandoverOk reply is dropped before the decision is recorded.
    DropReplyBeforeRecord,
    /// The CommitHandoverOk reply is dropped after the decision is recorded.
    DropReplyAfterRecord,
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

/// Live sessions counted by the control channel, split by kind: local PTYs, ssh (remote)
/// sessions and paired sessions, by todo 11's live definition (the same fields
/// TerminalService::describe_live_sessions reports): a local PTY whose reader is still open, an
/// ssh or paired session that is connected. Q12: an exited or disconnected entry never counts.
/// No I/O: the process start time describe_live_sessions also reads is not needed for a count,
/// so this stays safe for the synchronous decisions taken under the status lock.
pub fn live_session_counts(terminals: &Arc<TerminalService>) -> (u32, u32, u32) {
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
pub fn live_session_count(terminals: &Arc<TerminalService>) -> u32 {
    let (local, remote, paired) = live_session_counts(terminals);
    local + remote + paired
}

/// Counts (local, ssh, paired) entries by todo 11's live definition.
pub fn count_live(sessions: &[crate::daemon::protocol::LiveSessionInfo]) -> (u32, u32, u32) {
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

pub struct RetirementGuard {
    manager: Arc<HandoverManager>,
    terminals: Arc<TerminalService>,
    /// What holds it, for the refusal of a commit that waited for it in vain.
    what: std::borrow::Cow<'static, str>,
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
        {
            let mut holders = self.manager.request_holders.lock();
            if let Some(count) = holders.get_mut(&self.what) {
                *count -= 1;
                if *count == 0 {
                    holders.remove(&self.what);
                }
            }
        }
        if *requests == 0 {
            self.manager.in_flight_zero.notify_all();
            self.manager.check_retirement_locked(&self.terminals);
        }
    }
}

pub struct SpawnOwnerGuard {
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

type CommitCallbacks = Arc<Mutex<Vec<Box<dyn FnOnce() + Send + 'static>>>>;

pub struct HandoverManager {
    pub status: Arc<RwLock<HandoverStatus>>,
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
    /// Ticked when a refusing spawn gate admits spawns again.
    spawn_gate_reopened: tokio::sync::watch::Sender<u64>,
    /// Set once the commit decision is written and the public listeners belong to the
    /// successor. Every accept loop then closes its own listener copy: a draining predecessor
    /// that kept it open left the path connectable with nobody accepting, so after the owner
    /// retired admission saw "lock free, endpoint Silent" and started nothing (run-int1 Q08b).
    listeners_handed_over: tokio::sync::watch::Sender<bool>,
    /// Accepts completed per public listener (canonical, control, agent-state); exposed on the
    /// QA channel so a candidate can prove it accepted nothing before commit.
    accept_counts: [std::sync::atomic::AtomicU64; 3],
    spawn_owners: std::sync::atomic::AtomicUsize,
    pub legacy_socket_path: Arc<RwLock<Option<PathBuf>>>,
    canonical_lock_files: Arc<Mutex<Option<DaemonLockFiles>>>,
    /// The continuity store a commit closes before the successor may read it.
    pane_store: std::sync::OnceLock<Arc<PaneContinuityStore>>,
    canonical_socket_path: PathBuf,
    is_draining: Arc<AtomicBool>,
    pub in_flight: Mutex<usize>,
    /// What the guards counted in `in_flight` are held for. Locked only under `in_flight`.
    request_holders: Mutex<std::collections::BTreeMap<std::borrow::Cow<'static, str>, usize>>,
    /// Signalled whenever in_flight returns to zero; the Committing gate waits on it.
    in_flight_zero: parking_lot::Condvar,
    commit_fault: Mutex<Option<CommitFault>>,
    /// Local sessions this daemon exported to a candidate. After commit they belong to the
    /// successor and every request for one is answered SESSION_NOT_OWNED here.
    transferred_locals: Mutex<std::collections::HashSet<String>>,
    #[cfg(feature = "test-support")]
    committing_hook: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Set by `force_prepared_for_test`: the fixture's commit takes the v5 path whatever
    /// `FERRYX_HANDOVER_V5` the test process inherited.
    #[cfg(all(unix, feature = "test-support"))]
    v5_pinned_for_test: AtomicBool,
    /// Test seam: replaces only the OS job start of a RequestUpgrade candidate start.
    #[cfg(all(feature = "test-support", unix))]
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
    /// Called with `true` when the accept gate closes for a commit (before the in-flight drain)
    /// and with `false` when an aborted commit reopens it: requests that only wait for a reply
    /// end on it, so they never count as in-flight work the drain waits for.
    gate_callbacks: Mutex<Vec<Box<dyn Fn(bool) + Send + Sync + 'static>>>,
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
    pub fn recorded_agent_conversations(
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
    pub fn set_agent_states(&self, states: Arc<super::agent_state::AgentStateHub>) {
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
    pub fn decision_missing(
        recorded: &Result<Option<super::handover_transaction::HandoverState>, String>,
    ) -> bool {
        matches!(recorded, Ok(None))
    }

    /// The accounting field a decision record leaves unpopulated by construction, `None` when it
    /// carries every field. This is what the typed warning names, and what keeps "unpopulated"
    /// distinguishable from "not committed".
    pub fn unpopulated_accounting(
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
    pub fn accounting_declaration(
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

    /// Subscribe before [`Self::retain_spawn_owner`] to learn when a refusal is worth retrying.
    pub fn subscribe_spawn_gate(&self) -> tokio::sync::watch::Receiver<u64> {
        self.spawn_gate_reopened.subscribe()
    }

    fn reopen_spawn_gate(&self) {
        self.spawn_gate_reopened
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub fn retain_spawn_owner(self: &Arc<Self>) -> Result<SpawnOwnerGuard, String> {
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
            spawn_gate_reopened: tokio::sync::watch::channel(0).0,
            listeners_handed_over: tokio::sync::watch::channel(false).0,
            accept_counts: Default::default(),
            spawn_owners: std::sync::atomic::AtomicUsize::new(0),
            legacy_socket_path: Arc::new(RwLock::new(None)),
            canonical_lock_files: Arc::new(Mutex::new(None)),
            pane_store: std::sync::OnceLock::new(),
            canonical_socket_path,
            is_draining: Arc::new(AtomicBool::new(false)),
            in_flight: Mutex::new(0),
            request_holders: Mutex::default(),
            in_flight_zero: parking_lot::Condvar::new(),
            commit_fault: Mutex::new(None),
            transferred_locals: Mutex::new(std::collections::HashSet::new()),
            #[cfg(feature = "test-support")]
            committing_hook: Mutex::new(None),
            #[cfg(all(unix, feature = "test-support"))]
            v5_pinned_for_test: AtomicBool::new(false),
            #[cfg(all(feature = "test-support", unix))]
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
            gate_callbacks: Mutex::new(Vec::new()),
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
    pub fn expect_commit_reply(&self) -> oneshot::Sender<()> {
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

    /// Registers `callback` for every close (`true`) and reopen (`false`) of the accept gate. A
    /// commit closes it before it waits for in-flight requests to finish.
    pub fn on_accept_gate<F>(&self, callback: F)
    where
        F: Fn(bool) + Send + Sync + 'static,
    {
        self.gate_callbacks.lock().push(Box::new(callback));
    }

    /// Registers the store whose writes end with this daemon's ownership.
    pub(crate) fn guard_pane_writes(&self, store: Arc<PaneContinuityStore>) {
        if self.pane_store.set(store).is_err() {
            tracing::warn!("a pane continuity store is already registered for handover");
        }
    }

    /// Blocking: closing waits for the store writes in progress.
    fn set_pane_writes_closed(&self, closed: bool) {
        if let Some(store) = self.pane_store.get() {
            store.set_writes_closed(closed);
        }
    }

    pub fn set_lock_files(&self, lock_files: DaemonLockFiles) {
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
    #[cfg(any(feature = "test-support", feature = "local-split-qa"))]
    pub fn inject_commit_fault(&self, fault: Option<CommitFault>) {
        *self.commit_fault.lock() = fault;
    }

    pub fn commit_fault(&self) -> Option<CommitFault> {
        *self.commit_fault.lock()
    }

    /// Records a local session exported over the handover socket.
    #[cfg(unix)]
    pub fn note_transferred_local(&self, session_id: &str) {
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

    pub fn transferred_locals(&self) -> Vec<String> {
        self.transferred_locals.lock().iter().cloned().collect()
    }

    /// True once a committed decision handed session_id to the successor.
    pub fn session_not_owned(&self, session_id: &str) -> bool {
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
    #[cfg(feature = "test-support")]
    pub fn force_prepared_for_test(&self, legacy: PathBuf) {
        #[cfg(unix)]
        self.v5_pinned_for_test.store(true, Ordering::SeqCst);
        *self.legacy_socket_path.write() = Some(legacy);
        *self.status.write() = HandoverStatus::Prepared;
    }

    /// Test fixture: a manager whose handover committed, so it drains and refuses new spawns.
    #[cfg(feature = "test-support")]
    pub fn force_draining_for_test(&self) {
        *self.status.write() = HandoverStatus::Draining;
        self.is_draining.store(true, Ordering::SeqCst);
    }

    /// Test hook: signalled once the Committing gate is closed.
    #[cfg(feature = "test-support")]
    pub fn notify_when_committing(&self, hook: std::sync::mpsc::Sender<()>) {
        *self.committing_hook.lock() = Some(hook);
    }

    /// Test hook: RequestUpgrade starts its candidate through this starter instead of the OS
    /// supervisor; the request write, its authorization and the admission lock stay real.
    #[cfg(all(feature = "test-support", unix))]
    pub fn set_candidate_starter(
        &self,
        starter: Arc<dyn crate::daemon::handover_request::CandidateStarter + Send + Sync>,
    ) {
        *self.candidate_starter.lock() = Some(starter);
    }

    #[cfg(all(feature = "test-support", unix))]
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
        #[cfg(feature = "test-support")]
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
        self.set_pane_writes_closed(false);
        self.set_accept_gate(true);
    }

    fn set_accept_gate(&self, open: bool) {
        self.accept_gate.send_replace(open);
        for callback in self.gate_callbacks.lock().iter() {
            callback(!open);
        }
    }

    pub fn accept_gate_open(&self) -> bool {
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
    pub async fn gated_accept<T, F>(&self, mut accept: impl FnMut() -> F) -> Option<T>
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
    #[cfg(feature = "local-split-qa")]
    pub(crate) fn accept_count(&self, role: AuthorityListenerRole) -> u64 {
        self.accept_counts[role.index()].load(Ordering::SeqCst)
    }

    pub fn status(&self) -> HandoverStatus {
        *self.status.read()
    }

    /// Control-v1 RetireWhenIdle, decided under the status write lock. Returns the live count.
    /// Active (with or without spawns in flight) becomes Retiring; every other status is left
    /// unchanged. The caller re-checks the exit predicate after its response is flushed.
    pub fn control_retire_when_idle(&self, terminals: &Arc<TerminalService>) -> u32 {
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
    pub fn control_shutdown(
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
            self.reopen_spawn_gate();
        }
        decision
    }

    /// Wakes the control retirement task once a Retiring daemon is empty.
    pub fn retiring_ready(&self) -> Arc<tokio::sync::Notify> {
        self.retiring_ready.clone()
    }

    #[cfg(feature = "test-support")]
    pub fn retiring_signalled(&self) -> bool {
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
        #[cfg(all(unix, feature = "test-support"))]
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

        // Closed before the decision: once it is readable, the successor may read the store.
        self.set_pane_writes_closed(true);
        if let Err(error) = self.record_decision(true) {
            self.set_pane_writes_closed(false);
            return Err(error);
        }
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
            let holders = self.request_holder_names();
            self.reopen_commit_gate();
            return Err(format!(
                "{HANDOVER_BUSY}: in-flight requests did not finish within {COMMIT_DRAIN_DEADLINE:?}: {holders}"
            ));
        }
        // Closed before the decision: once it is readable, the successor may read the store, so
        // every accepted layout write is already on disk. `reopen_commit_gate` undoes this.
        self.set_pane_writes_closed(true);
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
        self.set_pane_writes_closed(false);
        self.reopen_spawn_gate();
        Ok(())
    }

    /// What holds the in-flight requests, for a log line: a name and how often.
    fn request_holder_names(&self) -> String {
        self.request_holders
            .lock()
            .iter()
            .map(|(what, count)| format!("{what} ({count})"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn retain_request(
        self: &Arc<Self>,
        terminals: Arc<TerminalService>,
    ) -> Result<RetirementGuard, String> {
        self.retain_request_for("request", terminals)
    }

    /// Keeps the daemon from retiring, and a commit from being decided, while `what` is served.
    pub fn retain_request_for(
        self: &Arc<Self>,
        what: impl Into<std::borrow::Cow<'static, str>>,
        terminals: Arc<TerminalService>,
    ) -> Result<RetirementGuard, String> {
        let what = what.into();
        let mut requests = self.in_flight.lock();
        match self.status() {
            HandoverStatus::Retired => return Err("HOST_UNAVAILABLE".into()),
            HandoverStatus::Committing => {
                return Err(format!("{HANDOVER_BUSY}: handover is committing"));
            }
            _ => {}
        }
        *requests = requests.checked_add(1).ok_or("CAPACITY_EXCEEDED")?;
        *self.request_holders.lock().entry(what.clone()).or_default() += 1;
        Ok(RetirementGuard {
            manager: self.clone(),
            terminals,
            what,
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
