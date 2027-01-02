//! What this start does about the panes of an earlier daemon, decided before any client is
//! accepted: which records are lost, which ids replace them, what the layouts then show, and which
//! spawn claims the daemon holds for them. No process is started here; the queued restores are
//! taken from [`RecoveryPlan`].
//!
//! The records are written first, with each lost pane's `replacementId`, then the layouts. Every
//! start applies all recorded replacements to the layouts again, which repairs a crash between the
//! two writes.

use super::generation::{Generation, GenerationGap, PendingGeneration};
use super::records::{awaits_exit, mark_awaiting_exit};
use super::records::{current_id_in, RestoreSpawn};
use super::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneProcess, PaneRecord, PaneRecords, PaneState,
    PaneStoreError, PaneTab,
};
use crate::daemon::protocol::{PaneContinuityState, TerminalStartup};
use crate::daemon::session_service::{
    DaemonSessionService, SpawnClaim, SpawnClaimKeys, SpawnClaims,
};
use crate::remote::machine_protocol::{SharedPane, SharedTab};
use crate::terminal::foreground::ProcessSnapshot;
use ferryx_foundation::util::process_exit::{ExitObservation, ExitWatch};
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt as _, StreamExt as _};
use parking_lot::Mutex;
#[cfg(feature = "test-support")]
use std::sync::atomic::AtomicUsize;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    convert::Infallible,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "test-support")]
use tokio::sync::oneshot;

/// An exit this close before a shutdown, a reboot or the last sign of a killed daemon is taken to be
/// caused by it.
const SHUTDOWN_WINDOW_MS: u64 = 30_000;
/// Boot times further apart than this name different boots; platforms report them with jitter.
const BOOT_TIME_JITTER_MS: u64 = 10_000;
/// A restored pane that lived this long starts counting attempts again.
pub(super) const SURVIVAL_MS: u64 = 10 * 60 * 1000;
/// Restores without surviving [`SURVIVAL_MS`] after which only the user starts one.
pub const MAX_RESTORE_ATTEMPTS: u32 = 2;
const FIRST_WRITE_RETRY: Duration = Duration::from_millis(200);
const MAX_WRITE_RETRY: Duration = Duration::from_secs(30);

pub const REASON_WORKSPACE_MISSING: &str = "workspaceMissing";
pub const REASON_WORKTREE_MISSING: &str = "worktreeMissing";
pub const REASON_PROCESS_SURVIVED: &str = "processSurvived";
pub const REASON_AGENT_NOT_RESUMABLE: &str = "agentNotResumable";
pub const REASON_ENDED_AT_SHUTDOWN: &str = "endedAtShutdown";
pub const REASON_ATTEMPTS_EXHAUSTED: &str = "restoreAttemptsExhausted";
pub const REASON_NO_RECORD: &str = "noRecord";

/// One pane the daemon is going to bring back, with the spawn claim held for it. Dropping it
/// releases the claim.
pub struct QueuedRestore {
    pub restore: RestoreSpawn,
    /// The record as planned: cwd, size, account, worktree, kind and provider session.
    pub record: PaneRecord,
    /// `AgentResume` for an agent pane, `None` for a shell.
    pub startup: Option<TerminalStartup>,
    /// `None` when an earlier pane of the plan holds the same conversation.
    pub(crate) claim: Option<SpawnClaim>,
}

/// The queued restores of this start, and the layout leaves no record or session explains.
#[derive(Default)]
pub struct RecoveryPlan {
    queue: Mutex<VecDeque<QueuedRestore>>,
    /// Held while recorded project removals are finished; taken before `spawn_lock`.
    pub(crate) finishing_removals: tokio::sync::Mutex<()>,
    /// Held while a removal is recorded and the catalog drops its project, and while the desktop's
    /// project list is taken over, so that list never brings a project back. Never held across a
    /// close; taken after `spawn_lock`.
    pub(crate) project_list: tokio::sync::Mutex<()>,
    /// Told when a restore is queued.
    pub(super) queued: tokio::sync::Notify,
    /// Restores that could not see whether their agent still runs, until a listing works.
    unlisted: Mutex<Vec<QueuedRestore>>,
    orphans: Mutex<HashSet<String>>,
    /// Restores whose workspace or worktree was not there; judged again after the boot scan.
    pending: Mutex<Vec<QueuedRestore>>,
    /// Hibernated panes in the same situation.
    absent_hibernated: Mutex<Vec<String>>,
    /// The plan, while its records could not be written.
    unwritten_records: Mutex<Option<Arc<PlanInput>>>,
    /// The part of the plan waiting for processes that are still ending, or, without any, for a
    /// process listing.
    dying: Mutex<Option<Dying>>,
    /// Recorded processes this daemon saw exit. One nobody has reaped yet still looks alive.
    pub exited: Arc<Mutex<Vec<PaneProcess>>>,
    /// Replaces [`DYING_PROCESS_BOUND`].
    #[cfg(feature = "test-support")]
    pub dying_bound: Mutex<Option<Duration>>,
    /// Told when settling starts to wait for processes to exit.
    #[cfg(feature = "test-support")]
    pub awaiting_exits: tokio::sync::Notify,
    /// The records header this daemon could not stamp yet. While set, nothing is planned or
    /// restored.
    pub(super) unopened: Mutex<Option<Arc<PendingGeneration>>>,
    unwritten_layouts: AtomicBool,
    /// How many of the next process listings fail.
    #[cfg(feature = "test-support")]
    pub listing_failures: Arc<AtomicUsize>,
    /// Processes whose command cannot be read, as while one exits or execs.
    #[cfg(feature = "test-support")]
    pub unreadable_processes: Arc<Mutex<HashSet<u32>>>,
    /// Told each time the wait for a listing finds that it still fails.
    #[cfg(feature = "test-support")]
    pub listing_failed: tokio::sync::Notify,
    /// Holds the next planning until the test releases it.
    #[cfg(feature = "test-support")]
    pub planning_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Told when settling starts to wait for a handover to be aborted.
    #[cfg(feature = "test-support")]
    pub awaiting_reopen: tokio::sync::Notify,
    /// One user retry per pane at a time, so two retries of a pane give one session.
    pub(super) retries: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl RecoveryPlan {
    pub(super) fn listing(&self) -> Listing {
        Listing {
            taken: Default::default(),
            exited: Arc::clone(&self.exited),
            #[cfg(feature = "test-support")]
            failures: Arc::clone(&self.listing_failures),
            #[cfg(feature = "test-support")]
            unreadable: Arc::clone(&self.unreadable_processes),
        }
    }

    /// The next pane to restore, in replaced-id order.
    pub fn take_next(&self) -> Option<QueuedRestore> {
        self.queue.lock().pop_front()
    }

    /// How many panes no restore has taken yet.
    #[cfg(feature = "test-support")]
    pub fn queue_len(&self) -> usize {
        self.queue.lock().len()
    }

    fn enqueue(&self, restores: Vec<QueuedRestore>) {
        self.queue.lock().extend(restores);
        self.queued.notify_one();
    }

    /// Holds a restore back until the processes can be listed.
    pub(super) fn await_listing(&self, restore: QueuedRestore) {
        self.unlisted.lock().push(restore);
    }

    fn dying_bound(&self) -> Duration {
        #[cfg(feature = "test-support")]
        if let Some(bound) = *self.dying_bound.lock() {
            return bound;
        }
        DYING_PROCESS_BOUND
    }

    fn awaits_directories(&self) -> bool {
        !self.pending.lock().is_empty() || !self.absent_hibernated.lock().is_empty()
    }

    pub(super) fn awaits_listing(&self) -> bool {
        !self.unlisted.lock().is_empty()
    }

    pub(super) fn orphan_ids(&self) -> Vec<String> {
        self.orphans.lock().iter().cloned().collect()
    }

    pub(super) fn forget_orphan(&self, session_id: &str) {
        self.orphans.lock().remove(session_id);
    }

    /// What a session row says about a layout leaf that has no record: interrupted, and left to
    /// the client's Retry.
    pub fn orphan_continuity(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::PaneContinuity> {
        self.orphans
            .lock()
            .contains(session_id)
            .then(|| crate::daemon::protocol::PaneContinuity {
                state: PaneContinuityState::Interrupted,
                owned: false,
                recovered_from: None,
                awaits_tab_in: None,
                unclaimed: false,
                background: false,
                may_return: None,
                reason: Some(REASON_NO_RECORD.into()),
            })
    }
}

pub(super) enum Workspace {
    Present,
    Missing(&'static str),
}

/// What a plan is made from, kept so a failed write can be tried again.
struct PlanInput {
    evidence: Evidence,
    /// The records of earlier daemons; panes opened since are not judged.
    ids: HashSet<String>,
}

/// The part of a plan that is not judged yet.
struct Dying {
    input: Arc<PlanInput>,
    /// What each pane still waits for. A pane without an entry waits for a process listing.
    processes: HashMap<String, Vec<PaneProcess>>,
    /// Set when the waiting starts, once clients are served.
    until: Option<tokio::time::Instant>,
}

/// What the planner knows about this start besides the record itself.
#[derive(Clone, Copy)]
struct Evidence {
    handover: bool,
    /// When the previous daemon entered shutdown.
    stopped_at_ms: Option<u64>,
    /// This boot, when the previous daemon ran under another one.
    rebooted_at_ms: Option<u64>,
    /// The last sign of life of a previous daemon that neither stopped nor lost its boot: it was
    /// killed, and a kill of its whole process group can end the panes first.
    died_at_ms: Option<u64>,
    boot_time_ms: Option<u64>,
    now_ms: u64,
}

impl Evidence {
    fn ended_with_daemon(&self, at_ms: u64) -> bool {
        [self.stopped_at_ms, self.rebooted_at_ms, self.died_at_ms]
            .into_iter()
            .flatten()
            .any(|end| at_ms <= end && end - at_ms < SHUTDOWN_WINDOW_MS)
    }
}

const DYING_PROCESS_BOUND: Duration = Duration::from_secs(5);

enum Verdict {
    Keep,
    /// Judge it again: whether its agent still runs could not be seen.
    Wait,
    /// Restore under a new id, or under the record's own id when `reuse_id`.
    Restore {
        reuse_id: bool,
    },
}

/// The process listing of one recovery pass, taken when first needed.
#[derive(Default)]
pub(super) struct Listing {
    taken: std::cell::OnceCell<Option<ProcessSnapshot>>,
    exited: Arc<Mutex<Vec<PaneProcess>>>,
    #[cfg(feature = "test-support")]
    failures: Arc<AtomicUsize>,
    #[cfg(feature = "test-support")]
    unreadable: Arc<Mutex<HashSet<u32>>>,
}

/// The processes could not be listed, so an agent nobody recorded may still run.
#[derive(Debug)]
pub(super) struct Unlisted;

impl Listing {
    fn get(&self) -> Result<&ProcessSnapshot, Unlisted> {
        self.taken
            .get_or_init(|| {
                #[cfg(feature = "test-support")]
                if self
                    .failures
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
                {
                    return None;
                }
                crate::terminal::foreground::capture_process_snapshot()
                    .inspect_err(|error| {
                        tracing::warn!(%error, "Listing processes for a lost pane failed");
                    })
                    .ok()
            })
            .as_ref()
            .ok_or(Unlisted)
    }

    fn command(&self, pid: u32) -> Option<String> {
        #[cfg(feature = "test-support")]
        if self.unreadable.lock().contains(&pid) {
            return None;
        }
        crate::terminal::foreground::process_command(pid)
    }

    fn shows_alive(&self, process: &PaneProcess) -> bool {
        if self.exited.lock().contains(process) {
            return false;
        }
        let is_it = |started: u64| {
            process
                .start_time
                .is_none_or(|recorded| recorded == started)
        };
        match ferryx_foundation::util::process_start_time(process.pid) {
            Some(started) => is_it(started),
            // One that may not be opened still runs; the listing dates it without opening it.
            #[cfg(windows)]
            None if !crate::terminal::foreground::process_exited(process.pid) => match self.get() {
                Ok(snapshot) => snapshot.start_time(process.pid).is_some_and(is_it),
                Err(Unlisted) => true,
            },
            None => false,
        }
    }
}

/// For a caller without a listing of its own.
pub(super) fn process_alive(process: &PaneProcess) -> bool {
    Listing::default().shows_alive(process)
}

/// Whether the daemon can bring the pane back itself. An agent it cannot prove the working
/// directory of is left to the client path.
pub(super) fn resumable(record: &PaneRecord) -> bool {
    record.kind == PaneKind::Shell
        || (record
            .provider_session
            .as_ref()
            .is_some_and(|provider| provider.transcript_path.is_none())
            && record
                .agent_type
                .as_deref()
                .is_some_and(crate::terminal::resume_cwd::machine_spawn_admits_agent))
}

/// Leaves the pane without a process until the user retries it.
pub(super) fn park(record: &mut PaneRecord, state: PaneContinuityState, reason: &str) {
    record.state = PaneState::NotRunning;
    record.continuity = PaneContinuity {
        state,
        reason: Some(reason.into()),
    };
}

/// An agent that quit because the machine or the daemon was going down is still the pane's agent.
fn restore_ended_agent(record: &mut PaneRecord, evidence: &Evidence) -> bool {
    let ended = record.kind == PaneKind::Shell
        && record.agent_type.is_some()
        && record
            .agent_ended_at_ms
            .is_some_and(|at| evidence.ended_with_daemon(at));
    if ended {
        record.kind = PaneKind::Agent;
        record.agent_ended_at_ms = None;
    }
    ended
}

/// Whether a start can offer a pane that exited with `code` again, because its process may have
/// ended with the machine. Both the plan and the answer to clients follow it: only an end that
/// nothing takes back makes a client drop the pane's tab.
pub(super) fn exit_may_return(code: Option<i32>) -> bool {
    code != Some(0)
}

fn parked_as_missing(record: &PaneRecord) -> bool {
    record.continuity.state == PaneContinuityState::Failed
        && matches!(
            record.continuity.reason.as_deref(),
            Some(REASON_WORKSPACE_MISSING | REASON_WORKTREE_MISSING)
        )
}

/// An agent of the pane's family in the session its child led, no older than that child. A child
/// pid that now names another process proves nothing.
#[cfg(unix)]
fn session_agent(record: &PaneRecord, listing: &Listing) -> Result<Option<PaneProcess>, Unlisted> {
    let (Some(leader), Some(agent)) = (record.processes.first(), record.agent_type.as_deref())
    else {
        return Ok(None);
    };
    let Some(leader_started) = leader.start_time else {
        return Ok(None);
    };
    if ferryx_foundation::util::process_start_time(leader.pid)
        .is_some_and(|started| started != leader_started)
    {
        return Ok(None);
    }
    let mut found = listing.get()?.agents_in_session(leader.pid, agent);
    Ok(found.find_map(|pid| {
        let started = ferryx_foundation::util::process_start_time(pid)?;
        let process = PaneProcess {
            pid,
            start_time: Some(started),
        };
        // One seen to exit stays listed by name until somebody reaps it.
        (started >= leader_started && !listing.exited.lock().contains(&process)).then_some(process)
    }))
}

/// Windows has no sessions to search, and the processes of a closed pseudoconsole do not all end
/// with the daemon at once (one still starting, or busy in its close handler). A command line that
/// names this conversation finds them, recorded or not.
#[cfg(windows)]
fn session_agent(record: &PaneRecord, listing: &Listing) -> Result<Option<PaneProcess>, Unlisted> {
    let (Some(agent), Some(provider)) = (
        record.agent_type.as_deref(),
        record.provider_session.as_ref(),
    ) else {
        return Ok(None);
    };
    let found = listing.get()?.resuming(agent, &provider.id);
    Ok(found.and_then(|pid| {
        let start_time = ferryx_foundation::util::process_start_time(pid);
        // Without a start time it exited meanwhile, or may not be opened.
        (start_time.is_some() || !crate::terminal::foreground::process_exited(pid))
            .then_some(PaneProcess { pid, start_time })
    }))
}

#[cfg(not(any(unix, windows)))]
fn session_agent(
    _record: &PaneRecord,
    _listing: &Listing,
) -> Result<Option<PaneProcess>, Unlisted> {
    Ok(None)
}

/// The process that keeps this pane's conversation from being started again, with its command
/// where readable. A leftover shell does not; a process that cannot be told apart does. Blocking.
pub(super) fn living_agent(
    record: &PaneRecord,
    listing: &Listing,
) -> Result<Option<(PaneProcess, Option<String>)>, Unlisted> {
    let Some(agent) = record.agent_type.as_deref() else {
        return Ok(None);
    };
    for (index, process) in record.processes.iter().enumerate() {
        if !listing.shows_alive(process) {
            continue;
        }
        // On Windows the listing says whether an agent is this process or still runs under it.
        #[cfg(windows)]
        if let Ok(snapshot) = listing.get() {
            let Some(pid) = snapshot.living(process.pid, agent) else {
                continue;
            };
            let start_time = ferryx_foundation::util::process_start_time(pid);
            return Ok(Some((
                PaneProcess { pid, start_time },
                listing.command(pid),
            )));
        }
        let command = listing.command(process.pid);
        // Entries after the pane's child were recorded as its agent. On Windows this is reached
        // only without a listing, and a shell may still have the agent under it.
        let blocks = index > 0
            || cfg!(windows)
            || command.as_deref().is_none_or(|command| {
                crate::terminal::foreground::runs_agent(command, agent)
                    || !crate::terminal::foreground::is_shell_command(command)
            });
        if blocks {
            return Ok(Some((process.clone(), command)));
        }
    }
    Ok(session_agent(record, listing)?.map(|found| {
        let command = listing.command(found.pid);
        (found, command)
    }))
}

/// Records an agent that outlived its pane's child before the daemon first observed it.
fn adopt_unobserved_agent(record: &mut PaneRecord, listing: &Listing) {
    // A Windows match is by command line: it may refuse a resume but is never recorded, since a
    // close ends what the record holds.
    if cfg!(unix)
        && record.kind == PaneKind::Agent
        && !record
            .processes
            .iter()
            .any(|process| listing.shows_alive(process))
    {
        // Without a listing `living_agent` says so too, and the pane waits.
        if let Ok(found) = session_agent(record, listing) {
            record.processes.extend(found);
        }
    }
}

/// Only a pane the user can retry keeps that reason; any other is judged by its process.
fn stays_older_version(record: &PaneRecord) -> bool {
    record.continuity.reason.as_deref()
        == Some(crate::daemon::pane_continuity::generation::OLDER_VERSION_RAN)
        && resumable(record)
}

/// The user can retry a pane that ended with the machine, unless its agent cannot be resumed.
fn park_ended_at_shutdown(record: &mut PaneRecord) {
    let reason = if resumable(record) {
        REASON_ENDED_AT_SHUTDOWN
    } else {
        REASON_AGENT_NOT_RESUMABLE
    };
    park(record, PaneContinuityState::Interrupted, reason);
}

/// Applies the loss rules to one record that no live session stands behind.
fn classify(
    record: &mut PaneRecord,
    evidence: &Evidence,
    listing: &Listing,
    workspace: impl FnOnce(&PaneRecord) -> Workspace,
) -> Verdict {
    match record.state {
        PaneState::Closing => {
            record.state = PaneState::Closed;
            return Verdict::Keep;
        }
        PaneState::Closed => return Verdict::Keep,
        PaneState::Exited => {
            if !evidence.handover
                && exit_may_return(record.exit_code)
                && evidence.ended_with_daemon(record.updated_at_ms)
            {
                restore_ended_agent(record, evidence);
                park_ended_at_shutdown(record);
            }
            return Verdict::Keep;
        }
        PaneState::Running | PaneState::Restoring => {}
        // Parked because its directory was away, which may have been for that start only.
        PaneState::NotRunning if !evidence.handover && parked_as_missing(record) => {}
        PaneState::Hibernated => {
            if parked_as_missing(record) && matches!(workspace(record), Workspace::Present) {
                record.continuity = PaneContinuity::default();
            }
            return Verdict::Keep;
        }
        PaneState::NotRunning => return Verdict::Keep,
    }
    adopt_unobserved_agent(record, listing);
    // Only a living agent keeps an agent pane from coming back; any process keeps a shell pane.
    let alive = if record.kind == PaneKind::Agent && record.agent_type.is_some() {
        living_agent(record, listing).map(|found| found.is_some())
    } else {
        Ok(record
            .processes
            .iter()
            .any(|process| listing.shows_alive(process)))
    };
    // A handover only continues the restores its predecessor had not started or decided.
    let carried = evidence.handover && !awaits_exit(record);
    if carried && (record.state != PaneState::Restoring || matches!(alive, Ok(true))) {
        return Verdict::Keep;
    }
    if stays_older_version(record) {
        record.state = PaneState::NotRunning;
        return Verdict::Keep;
    }
    let Ok(alive) = alive else {
        if record.state == PaneState::Running {
            mark_awaiting_exit(record);
        }
        return Verdict::Wait;
    };
    if alive {
        park(
            record,
            PaneContinuityState::Interrupted,
            REASON_PROCESS_SURVIVED,
        );
        return Verdict::Keep;
    }
    if restore_ended_agent(record, evidence) {
        park_ended_at_shutdown(record);
        return Verdict::Keep;
    }
    if !resumable(record) {
        park(
            record,
            PaneContinuityState::Interrupted,
            REASON_AGENT_NOT_RESUMABLE,
        );
        return Verdict::Keep;
    }
    let planned = record.state == PaneState::Restoring
        || (record.state == PaneState::NotRunning && record.recovered_from.is_some());
    let never_started =
        planned && record.processes.is_empty() && record.last_attempt_at_ms.is_none();
    // A handover takes the planned id and attempt count over as they are.
    if carried {
        return Verdict::Restore { reuse_id: true };
    }
    // Downtime is not survival. A live daemon clears the count itself once a pane has lasted;
    // a clean stop also proves how long it did.
    if record
        .last_attempt_at_ms
        .zip(evidence.stopped_at_ms)
        .is_some_and(|(started, stopped)| stopped.saturating_sub(started) >= SURVIVAL_MS)
    {
        record.attempts = 0;
    } else if record.attempts >= MAX_RESTORE_ATTEMPTS {
        park(
            record,
            PaneContinuityState::Failed,
            REASON_ATTEMPTS_EXHAUSTED,
        );
        return Verdict::Keep;
    }
    Verdict::Restore {
        reuse_id: never_started,
    }
}

/// Whether `process` was seen to exit by `until`.
async fn seen_to_exit(process: &PaneProcess, until: tokio::time::Instant) -> bool {
    match ExitWatch::observe(process.pid) {
        Ok(ExitObservation::Exited) => true,
        // Read again once watching, in case the pid was reused before.
        Ok(ExitObservation::Watch(watch)) => {
            !process_alive(process)
                || matches!(
                    tokio::time::timeout_at(until, watch.exited()).await,
                    Ok(Ok(()))
                )
        }
        // Nothing tells of its exit, so it is looked at again at the bound.
        Ok(ExitObservation::Unsupported) | Err(_) => {
            if process_alive(process) {
                tokio::time::sleep_until(until).await;
            }
            false
        }
    }
}

/// Waits until some of `panes` have nothing left to wait for, or `until`. Returns them with those
/// of their processes that were seen to exit.
async fn panes_done_waiting(
    panes: &HashMap<String, Vec<PaneProcess>>,
    until: tokio::time::Instant,
) -> Vec<(String, Vec<PaneProcess>)> {
    let mut waits = FuturesUnordered::new();
    for (id, processes) in panes {
        waits.push(async move {
            let mut exited = Vec::new();
            for process in processes {
                if seen_to_exit(process, until).await {
                    exited.push(process.clone());
                }
            }
            (id.clone(), exited)
        });
    }
    let mut done = Vec::new();
    done.extend(waits.next().await);
    // Those that ended together are judged together.
    while let Some(Some(pane)) = waits.next().now_or_never() {
        done.push(pane);
    }
    done
}

/// The sessions alive here, in an older daemon or in a retired keeper. Blocking.
fn held_sessions(
    store: &PaneContinuityStore,
    recorder: &super::records::PaneRecorder,
    terminals: &crate::terminal::TerminalService,
    router: &crate::daemon::proxy::SessionRouter,
    metadata: &parking_lot::RwLock<crate::daemon::session_service::SessionMetaTable>,
) -> HashSet<String> {
    let mut held: HashSet<String> = terminals.list_sessions().into_iter().collect();
    // The hub resumes these itself; a layout leaf of one is not an unrecorded pane either.
    held.extend(recorder.hub_resumed_ids());
    for peer in router.legacy_peers() {
        held.extend(peer.session_ids());
    }
    held.extend(metadata.read().keys().cloned());
    held.extend(
        store
            .records()
            .records
            .keys()
            .filter(|id| terminals.keeper_holds(id))
            .cloned(),
    );
    held
}

/// Marks the pane of `id` as restoring, under a new id unless `reuse_id`, and returns that id.
pub(super) fn file_restore(
    file: &mut PaneRecords,
    id: &str,
    reuse_id: bool,
    now_ms: u64,
) -> Option<String> {
    let mut next = file.records.get(id)?.clone();
    let next_id = if reuse_id {
        id.to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    next.session_id.clone_from(&next_id);
    // The new request id no longer tells a supervisor's pane.
    if super::records::is_background(&next) {
        next.tab = Some(PaneTab::Background);
    }
    next.client_request_id = format!("pane-restore-{next_id}");
    next.state = PaneState::Restoring;
    next.continuity = PaneContinuity {
        state: PaneContinuityState::Restoring,
        reason: None,
    };
    next.updated_at_ms = now_ms;
    if !reuse_id {
        next.processes.clear();
        next.last_attempt_at_ms = None;
        next.recovered_from = Some(id.to_string());
        let restoring = next.continuity.clone();
        // Earlier ids of this pane point straight at the new one.
        for earlier in file.records.values_mut() {
            if earlier.replacement_id.as_deref() == Some(id) {
                earlier.replacement_id = Some(next_id.clone());
            }
        }
        if let Some(replaced) = file.records.get_mut(id) {
            replaced.state = PaneState::Restoring;
            // Also drops the mark of a pane that was waiting for its processes.
            replaced.continuity = restoring;
            replaced.updated_at_ms = now_ms;
            replaced.replacement_id = Some(next_id.clone());
        }
    }
    file.records.insert(next_id.clone(), next);
    Some(next_id)
}

/// Classifies every record and allocates the replacements. Returns the ids to restore, and those
/// to judge again.
fn plan_records(
    file: &mut PaneRecords,
    evidence: &Evidence,
    held: &HashSet<String>,
    ids: &HashSet<String>,
    listing: &Listing,
    workspace: &dyn Fn(&PaneRecord) -> Workspace,
) -> (Vec<String>, HashSet<String>) {
    let mut queued = Vec::new();
    let mut waiting = HashSet::new();
    let ordered: Vec<String> = file
        .records
        .keys()
        .filter(|id| ids.contains(*id))
        .cloned()
        .collect();
    for id in ordered {
        let Some(record) = file.records.get_mut(&id) else {
            continue;
        };
        // A replaced record only maps its id; a held one is alive here or in an older daemon.
        if record.replacement_id.is_some() || held.contains(&id) {
            continue;
        }
        let before = record.clone();
        let verdict = classify(record, evidence, listing, workspace);
        if *record != before {
            record.updated_at_ms = evidence.now_ms;
        }
        let reuse_id = match verdict {
            Verdict::Keep => continue,
            Verdict::Wait => {
                waiting.insert(id);
                continue;
            }
            Verdict::Restore { reuse_id } => reuse_id,
        };
        queued.extend(file_restore(file, &id, reuse_id, evidence.now_ms));
    }
    // The ids of a pane that ended are settled with it, so they age out together.
    let settled: Vec<(String, PaneState, Option<i32>)> = file
        .records
        .iter()
        .filter(|(_, record)| record.replacement_id.is_some() && record.state != PaneState::Closed)
        .filter_map(|(id, record)| {
            let current = file.records.get(&current_id_in(&file.records, id))?;
            let state = match current.state {
                // Asked by its old id, the pane must not read as closed by a person.
                PaneState::Exited if exit_may_return(current.exit_code) => PaneState::Exited,
                PaneState::Exited | PaneState::Closed => PaneState::Closed,
                _ => return None,
            };
            if state == record.state {
                return None;
            }
            Some((id.clone(), state, current.exit_code))
        })
        .collect();
    for (id, state, exit_code) in settled {
        if let Some(record) = file.records.get_mut(&id) {
            record.state = state;
            if state == PaneState::Exited {
                record.exit_code = exit_code;
            }
            record.updated_at_ms = evidence.now_ms;
        }
    }
    (queued, waiting)
}

pub(super) fn for_each_leaf(pane: &mut SharedPane, visit: &mut impl FnMut(&mut SharedPane)) {
    match pane {
        SharedPane::Leaf { .. } => visit(pane),
        SharedPane::Split { first, second, .. } => {
            for_each_leaf(first, visit);
            for_each_leaf(second, visit);
        }
    }
}

/// Makes every leaf that names a replaced id name the current one.
pub(crate) fn name_current_ids(tabs: &mut [SharedTab], records: &BTreeMap<String, PaneRecord>) {
    for tree in tabs.iter_mut().filter_map(|tab| tab.pane_tree.as_mut()) {
        for_each_leaf(tree, &mut |leaf| {
            if let SharedPane::Leaf {
                backend_session_id, ..
            } = leaf
            {
                // A closed pane's leaf keeps its own id, so that it goes with the pane.
                let open = records
                    .get(backend_session_id.as_str())
                    .is_some_and(|record| record.state != PaneState::Closed);
                if open {
                    *backend_session_id = current_id_in(records, backend_session_id);
                }
            }
        });
    }
}

/// `pane` without the leaves `gone` names; the sibling takes a removed leaf's place.
fn without(pane: SharedPane, gone: &dyn Fn(&str, &str) -> bool) -> Option<SharedPane> {
    match pane {
        SharedPane::Leaf {
            ref leaf_id,
            ref backend_session_id,
            ..
        } => (!gone(leaf_id, backend_session_id)).then_some(pane),
        SharedPane::Split {
            direction,
            ratio,
            first,
            second,
        } => match (without(*first, gone), without(*second, gone)) {
            (Some(first), Some(second)) => Some(SharedPane::Split {
                direction,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (only, None) | (None, only) => only,
        },
    }
}

fn plan_tabs(tabs: &[SharedTab], records: &BTreeMap<String, PaneRecord>) -> Vec<SharedTab> {
    let mut tabs = tabs.to_vec();
    name_current_ids(&mut tabs, records);
    remove_leaves(&mut tabs, &|session_id| {
        let state = records.get(session_id).map(|record| record.state);
        let ended = matches!(state, Some(PaneState::Closed | PaneState::Exited));
        if ended {
            tracing::info!(
                session_id,
                ?state,
                "Removed an ended pane from the shared layout"
            );
        }
        ended
    });
    tabs
}

/// Drops the leaves `gone` names, and every tab that this leaves without a pane.
pub(crate) fn remove_leaves(tabs: &mut Vec<SharedTab>, gone: &dyn Fn(&str) -> bool) {
    remove_leaves_where(tabs, &|_, _, session_id| gone(session_id));
}

/// The same for leaves told apart by their tab, their own id and their session.
pub(super) fn remove_leaves_where(
    tabs: &mut Vec<SharedTab>,
    gone: &dyn Fn(&str, &str, &str) -> bool,
) {
    *tabs = std::mem::take(tabs)
        .into_iter()
        .filter_map(|mut tab| match tab.pane_tree.take() {
            None => Some(tab),
            Some(tree) => {
                let gone = |leaf: &str, session: &str| gone(&tab.id, leaf, session);
                let tree = without(tree, &gone)?;
                tab.pane_tree = Some(tree);
                Some(tab)
            }
        })
        .collect();
}

/// Blocking. Makes every layout name the current ids and drop ended panes, raising the revision
/// of each one that changes.
pub(super) fn rewrite_layouts(store: &PaneContinuityStore) -> Result<(), PaneStoreError> {
    let records = store.records();
    let Ok(()) = store.update_layouts_blocking(|file| {
        for layout in &mut file.layouts {
            let tabs = plan_tabs(&layout.tabs, &records.records);
            if tabs != layout.tabs {
                layout.tabs = tabs;
                layout.revision = layout.revision.saturating_add(1);
            }
        }
        Ok::<_, Infallible>(())
    })?;
    Ok(())
}

/// The terminal leaves of this daemon's own panes that no record explains.
fn unrecorded_leaves(
    store: &PaneContinuityStore,
    records: &BTreeMap<String, PaneRecord>,
    known: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mut found = HashSet::new();
    for layout in &store.layouts().layouts {
        for tree in layout.tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
            for_each_leaf(&mut tree.clone(), &mut |leaf| {
                if let SharedPane::Leaf {
                    backend_session_id,
                    pane_kind,
                    host_id: None,
                    ..
                } = leaf
                {
                    if pane_kind.as_deref().is_none_or(|kind| kind == "terminal")
                        && !backend_session_id.is_empty()
                        && !records.contains_key(backend_session_id.as_str())
                        && !known(backend_session_id)
                    {
                        found.insert(backend_session_id.clone());
                    }
                }
            });
        }
    }
    found
}

/// Takes the claims of one planned restore.
fn queue_restore(claims: &Arc<SpawnClaims>, record: PaneRecord) -> QueuedRestore {
    let startup = match (record.kind, &record.agent_type, &record.provider_session) {
        (PaneKind::Agent, Some(agent_type), Some(provider_session)) => {
            Some(TerminalStartup::AgentResume {
                agent_type: agent_type.clone(),
                provider_session: provider_session.clone(),
                profile: None,
            })
        }
        _ => None,
    };
    let keys = |startup: Option<&TerminalStartup>| {
        SpawnClaimKeys::new(
            &record.client_request_id,
            Some(record.session_id.clone()),
            startup,
        )
    };
    // Two panes on one conversation: the first holds it, the second claims when it is spawned,
    // waits for the first and then shows its session.
    let claim = claims.hold(keys(startup.as_ref()));
    QueuedRestore {
        restore: RestoreSpawn {
            session_id: record.session_id.clone(),
            recovered_from: record
                .recovered_from
                .clone()
                .unwrap_or_else(|| record.session_id.clone()),
            attempts: record.attempts,
            continuity: record.continuity.clone(),
            notice: None,
            preloaded_scrollback: None,
            account_id: None,
        },
        record,
        startup,
        claim,
    }
}

impl DaemonSessionService {
    /// Blocking. A check that fails for another reason than absence leaves the pane to its spawn.
    pub(super) fn pane_workspace(
        workspaces: &crate::daemon::workspace_service::DaemonWorkspaceService,
        record: &PaneRecord,
    ) -> Workspace {
        if crate::ssh::projects::is_remote(&record.workspace_id) {
            return Workspace::Present;
        }
        let Ok(catalog) = workspaces.catalog() else {
            return Workspace::Present;
        };
        let root = catalog
            .workspaces
            .get(&record.workspace_id)
            .map(|row| row.repo_root.clone())
            .or_else(|| {
                catalog
                    .desktop_local_projects
                    .iter()
                    .flatten()
                    .find(|member| member.workspace_id == record.workspace_id)
                    .map(|member| member.repo_root.clone())
            });
        let gone = |path: &Path| {
            std::fs::metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        if root.as_deref().is_none_or(gone) {
            return Workspace::Missing(REASON_WORKSPACE_MISSING);
        }
        // A pane whose directory is still there needs no repository scan.
        let Some(worktree) = record
            .worktree
            .as_ref()
            .filter(|_| gone(Path::new(&record.cwd)))
        else {
            return Workspace::Present;
        };
        let found = workspaces
            .worktree_manager(&record.workspace_id, false)
            .ok()
            .map(|manager| manager.find_worktree_by_slug(&worktree.ws_id, &worktree.slug));
        match found {
            Some(Ok(None)) => Workspace::Missing(REASON_WORKTREE_MISSING),
            _ => Workspace::Present,
        }
    }

    /// Plans the recovery of this start. Call it after adopted sessions and routes are in place
    /// and before any client is accepted. `generation` is what the previous daemon left, when the
    /// generation check could stamp over it. A write that fails is tried again by
    /// [`Self::settle_pending_restores`].
    pub async fn plan_pane_recovery(&self, handover: bool, generation: Option<Generation>) {
        #[cfg(feature = "test-support")]
        {
            let gate = self.recovery.planning_gate.lock().take();
            if let Some((reached, release)) = gate {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        self.park_removed_panes().await;
        let store = Arc::clone(&self.pane_continuity);
        let input = ferryx_foundation::task::spawn_blocking(move || {
            let records = store.records();
            // Without a stamp the file is still as the previous daemon left it.
            let (previous, last_alive_ms) = generation.map_or_else(
                || (records.header.clone(), store.last_alive_ms()),
                |generation| (generation.previous, generation.last_alive_ms),
            );
            let boot = ferryx_foundation::host_boot::host_boot_time_ms();
            let rebooted_at_ms = previous
                .host_boot_time_ms
                .zip(boot)
                .filter(|(before, now)| *now > before.saturating_add(BOOT_TIME_JITTER_MS))
                .map(|(_, now)| now);
            let killed = !handover && previous.stopping_at_ms.is_none() && rebooted_at_ms.is_none();
            PlanInput {
                evidence: Evidence {
                    handover,
                    stopped_at_ms: previous.stopping_at_ms,
                    boot_time_ms: boot,
                    rebooted_at_ms,
                    died_at_ms: last_alive_ms.filter(|_| killed),
                    now_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_millis() as u64),
                },
                ids: records.records.keys().cloned().collect(),
            }
        })
        .await;
        let input = match input {
            Ok(input) => Arc::new(input),
            Err(error) => {
                tracing::warn!(%error, "Planning pane recovery failed");
                return;
            }
        };
        // The processes of a closed terminal end moments after the daemon. Panes that still have
        // one are judged once it had time to exit, after readiness.
        let input = self.defer_dying_panes(input, None).await;
        // Planned only over a stamped header; the settling loop opens it and then writes this.
        if self.recovery.unopened.lock().is_some() {
            *self.recovery.unwritten_records.lock() = Some(input);
            return;
        }
        if let Err(error) = self.write_plan(Arc::clone(&input)).await {
            tracing::warn!(%error, "Could not write the pane recovery plan");
            *self.recovery.unwritten_records.lock() = Some(input);
        }
    }

    /// Keeps the panes of cut-off project removals from being restored. Only writes: ending their
    /// processes can take long and is left to [`Self::finish_recorded_removals`], which finds them
    /// through the reason given here. Panes an older daemon still runs are not restored anyway.
    async fn park_removed_panes(&self) {
        let gone = match self.recorded_removals().await {
            Ok((_, gone)) => gone,
            Err(error) => {
                tracing::warn!(%error, "Could not read the recorded project removals");
                return;
            }
        };
        if gone.is_empty() {
            return;
        }
        for workspace_id in &gone {
            // Logged there; the removal stays recorded.
            let _ = self.forget_layout(workspace_id).await;
        }
        let store = Arc::clone(&self.pane_continuity);
        let recorder = Arc::clone(&self.pane_records);
        let terminals = Arc::clone(&self.terminal_service);
        let router = Arc::clone(&self.session_router);
        let metadata = Arc::clone(&self.session_metadata);
        let parked = self
            .pane_records
            .apply(move |file| {
                let held = held_sessions(&store, &recorder, &terminals, &router, &metadata);
                for (id, record) in &mut file.records {
                    if !gone.contains(&record.workspace_id) || held.contains(id) {
                        continue;
                    }
                    match record.state {
                        PaneState::Closed => {}
                        PaneState::Exited => record.state = PaneState::Closed,
                        _ => park(
                            record,
                            PaneContinuityState::Interrupted,
                            REASON_PROCESS_SURVIVED,
                        ),
                    }
                }
            })
            .await;
        if let Err(error) = parked {
            tracing::warn!(%error, "Could not park the panes of removed projects");
        }
    }

    /// Takes the panes with a process that would block their restore out of `input`, unless the
    /// time they may wait is over. `until` is `None` before the waiting has started.
    async fn defer_dying_panes(
        &self,
        input: Arc<PlanInput>,
        until: Option<tokio::time::Instant>,
    ) -> Arc<PlanInput> {
        if until.is_some_and(|until| tokio::time::Instant::now() >= until) {
            return input;
        }
        let store = Arc::clone(&self.pane_continuity);
        let recorder = Arc::clone(&self.pane_records);
        let terminals = Arc::clone(&self.terminal_service);
        let router = Arc::clone(&self.session_router);
        let metadata = Arc::clone(&self.session_metadata);
        let candidates = Arc::clone(&input);
        let listing = self.recovery.listing();
        let found = ferryx_foundation::task::spawn_blocking(move || {
            let held = held_sessions(&store, &recorder, &terminals, &router, &metadata);
            let mut dying = HashMap::new();
            let mut deferred = HashSet::new();
            for (id, record) in &store.records().records {
                // A successor takes over only what its predecessor had left restoring.
                if (candidates.evidence.handover
                    && record.state != PaneState::Restoring
                    && !awaits_exit(record))
                    || !candidates.ids.contains(id)
                    || held.contains(id)
                    || record.replacement_id.is_some()
                    || !matches!(record.state, PaneState::Running | PaneState::Restoring)
                    // Never restored; marking would erase the reason.
                    || stays_older_version(record)
                {
                    continue;
                }
                let blocking: Vec<PaneProcess> =
                    if record.kind == PaneKind::Agent && record.agent_type.is_some() {
                        match living_agent(record, &listing) {
                            Ok(found) => found.map(|(process, _)| process).into_iter().collect(),
                            Err(Unlisted) => {
                                deferred.insert(id.clone());
                                continue;
                            }
                        }
                    } else {
                        record
                            .processes
                            .iter()
                            .filter(|p| listing.shows_alive(p))
                            .cloned()
                            .collect()
                    };
                if !blocking.is_empty() {
                    dying.insert(id.clone(), blocking);
                    deferred.insert(id.clone());
                }
            }
            (dying, deferred)
        })
        .await;
        let (dying, deferred) = match found {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "Looking for dying pane processes failed");
                return input;
            }
        };
        if deferred.is_empty() {
            return input;
        }
        let part = |ids: HashSet<String>| {
            Arc::new(PlanInput {
                evidence: input.evidence,
                ids,
            })
        };
        let marked = deferred.clone();
        let written = self
            .pane_continuity
            .update_records(move |file| {
                for id in &marked {
                    if let Some(record) = file.records.get_mut(id) {
                        if record.state == PaneState::Running {
                            mark_awaiting_exit(record);
                        }
                    }
                }
                Ok::<_, PaneStoreError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(
                ?error,
                "Could not mark the panes waiting for their processes"
            );
        }
        let now = part(input.ids.difference(&deferred).cloned().collect());
        self.add_dying(input.evidence, deferred, dying, until);
        now
    }

    fn add_dying(
        &self,
        evidence: Evidence,
        mut ids: HashSet<String>,
        mut processes: HashMap<String, Vec<PaneProcess>>,
        until: Option<tokio::time::Instant>,
    ) {
        let mut dying = self.recovery.dying.lock();
        let mut bound = until;
        if let Some(waiting) = dying.take() {
            ids.extend(waiting.input.ids.iter().cloned());
            processes.extend(waiting.processes);
            bound = waiting.until.or(until);
        }
        *dying = Some(Dying {
            input: Arc::new(PlanInput { evidence, ids }),
            processes,
            until: bound,
        });
    }

    /// Takes the panes `done` waiting out of `dying` and returns what is to be judged now. A pane
    /// that another process blocks waits on for the rest of the bound.
    async fn end_waiting(
        &self,
        mut dying: Dying,
        until: tokio::time::Instant,
        done: Vec<(String, Vec<PaneProcess>)>,
    ) -> Option<Arc<PlanInput>> {
        let mut ids = HashSet::new();
        let mut exited = Vec::new();
        for (id, processes) in done {
            dying.processes.remove(&id);
            ids.insert(id);
            exited.extend(processes);
        }
        // Without a start time a later process could not be told from the one that exited.
        let dated = exited.iter().all(|process| process.start_time.is_some());
        exited.retain(|process| process.start_time.is_some());
        self.recovery.exited.lock().extend(exited);
        let evidence = dying.input.evidence;
        let rest: HashSet<String> = dying.input.ids.difference(&ids).cloned().collect();
        if !rest.is_empty() {
            self.add_dying(evidence, rest, dying.processes, Some(until));
        }
        let mut judged = Arc::new(PlanInput { evidence, ids });
        if dated {
            judged = self.defer_dying_panes(judged, Some(until)).await;
        }
        (!judged.ids.is_empty()).then_some(judged)
    }

    /// Writes the records and then the layouts, and queues what they describe. An error means
    /// that nothing was written or queued.
    async fn write_plan(&self, input: Arc<PlanInput>) -> Result<(), PaneStoreError> {
        let store = Arc::clone(&self.pane_continuity);
        let recorder = Arc::clone(&self.pane_records);
        let workspaces = Arc::clone(&self.workspace_service);
        let terminals = Arc::clone(&self.terminal_service);
        let router = Arc::clone(&self.session_router);
        let metadata = Arc::clone(&self.session_metadata);
        let claims = Arc::clone(&self.spawn_claims);
        let ssh_panes = self
            .remote_sessions_path
            .with_file_name("paired_ssh_panes.json");
        let listing = self.recovery.listing();
        let evidence = input.evidence;
        let planned = ferryx_foundation::task::spawn_blocking(move || {
            let evidence = &input.evidence;
            let held = held_sessions(&store, &recorder, &terminals, &router, &metadata);
            let workspace = |record: &PaneRecord| Self::pane_workspace(&workspaces, record);
            let Ok((restores, absent, waiting)) = store.update_records_blocking(|file| {
                file.header.host_boot_time_ms =
                    evidence.boot_time_ms.or(file.header.host_boot_time_ms);
                let (queued, waiting) =
                    plan_records(file, evidence, &held, &input.ids, &listing, &workspace);
                let restores: Vec<PaneRecord> = queued
                    .iter()
                    .filter_map(|id| file.records.get(id).cloned())
                    .collect();
                let absent: Vec<PaneRecord> = file
                    .records
                    .values()
                    .filter(|record| {
                        record.state == PaneState::Hibernated && !held.contains(&record.session_id)
                    })
                    .cloned()
                    .collect();
                Ok::<_, Infallible>((restores, absent, waiting))
            })?;
            let records = store.records();
            // The records hold the mapping, so a failure here loses nothing.
            let layouts = rewrite_layouts(&store);
            // A handover too: its leaves that nothing adopted or drains are still unrecorded.
            let ssh_panes =
                crate::daemon::paired_ssh_panes::load(&ssh_panes).unwrap_or_else(|error| {
                    tracing::warn!(%error, "Could not read the SSH pane records");
                    Default::default()
                });
            let orphans = unrecorded_leaves(&store, &records.records, &|id| {
                held.contains(id)
                    || ssh_panes.contains_key(id)
                    || crate::terminal::paired_runtime::Runtime::owns(id)
                    || terminals.remote().contains(id)
                    || router.is_local_session(id)
                    || router.find_legacy_peer_for_session(id).is_some()
                    || terminals.keeper_holds(id)
            });
            // Panes whose directory is here claim first: a conversation held by a pane that has
            // to wait would block the others in every restore slot, and itself out of them.
            let (present, away): (Vec<PaneRecord>, Vec<PaneRecord>) = restores
                .into_iter()
                .partition(|record| matches!(workspace(record), Workspace::Present));
            let claim_all = |records: Vec<PaneRecord>| -> Vec<QueuedRestore> {
                records
                    .into_iter()
                    .map(|record| queue_restore(&claims, record))
                    .collect()
            };
            let queue = claim_all(present);
            let pending = claim_all(away);
            let absent: Vec<String> = absent
                .into_iter()
                .filter(|record| matches!(workspace(record), Workspace::Missing(_)))
                .map(|record| record.session_id)
                .collect();
            Ok::<_, PaneStoreError>((queue, pending, absent, orphans, layouts, waiting))
        })
        .await??;
        let (queue, pending, absent, orphans, layouts, waiting) = planned;
        if !waiting.is_empty() {
            self.add_dying(evidence, waiting, HashMap::new(), None);
        }
        match layouts {
            Ok(()) => self
                .layout_generation
                .send_modify(|value| *value = value.wrapping_add(1)),
            Err(error) => {
                tracing::warn!(%error, "Could not write the recovered pane layouts");
                self.recovery
                    .unwritten_layouts
                    .store(true, Ordering::Release);
            }
        }
        if !queue.is_empty() || !pending.is_empty() || !orphans.is_empty() {
            tracing::info!(
                restores = queue.len(),
                waiting = pending.len(),
                unrecorded = orphans.len(),
                "Planned pane recovery"
            );
        }
        self.recovery.enqueue(queue);
        self.recovery.pending.lock().extend(pending);
        self.recovery.absent_hibernated.lock().extend(absent);
        *self.recovery.orphans.lock() = orphans;
        Ok(())
    }

    /// Finishes what the plan could not do before clients were served: writes that failed, and
    /// panes whose directory was away until the boot scan had run.
    pub async fn settle_pending_restores(&self) {
        let mut tabs_missing = true;
        let mut delay = FIRST_WRITE_RETRY;
        let mut changed = self.pane_records.subscribe();
        loop {
            if self.pane_records.is_stopping() {
                return;
            }
            // Panes an earlier daemon left without a tab get theirs now. Which ones run is known
            // once the plan is written; it does not wait for the processes that are still ending.
            if tabs_missing && !self.recovery_unplanned() {
                tabs_missing = false;
                self.settle_document_keys().await;
                self.await_missing_tabs(None).await;
                ferryx_foundation::task::spawn(Self::place_when_due(
                    self.this.clone(),
                    self.pane_records.awaiting_tabs(),
                ));
            }
            let unopened = self.recovery.unopened.lock().clone();
            let unwritten = self.recovery.unwritten_records.lock().clone();
            let written = if let Some(pending) = unopened {
                self.open_pane_generation_now(pending).await.map(|_| ())
            } else if let Some(input) = unwritten {
                let written = self.write_plan(input).await;
                if written.is_ok() {
                    *self.recovery.unwritten_records.lock() = None;
                    // After the marker: a list read on this event is complete.
                    self.publish_processless_panes();
                }
                written
            } else if self
                .recovery
                .unwritten_layouts
                .swap(false, Ordering::AcqRel)
            {
                let written = self.write_layouts().await;
                if written.is_err() {
                    self.recovery
                        .unwritten_layouts
                        .store(true, Ordering::Release);
                }
                written
            } else {
                let dying = self.recovery.dying.lock().take();
                let input = match dying {
                    Some(mut dying) if !dying.processes.is_empty() => {
                        let bound = tokio::time::Instant::now() + self.recovery.dying_bound();
                        let until = *dying.until.get_or_insert(bound);
                        #[cfg(feature = "test-support")]
                        self.recovery.awaiting_exits.notify_one();
                        let done = tokio::select! {
                            done = panes_done_waiting(&dying.processes, until) => Some(done),
                            // A pane whose directory was away does not wait for these.
                            () = self.workspace_service.boot_scan_finished(),
                                if self.recovery.awaits_directories() => None,
                        };
                        if let Some(done) = done {
                            self.end_waiting(dying, until, done).await
                        } else {
                            *self.recovery.dying.lock() = Some(dying);
                            self.judge_absent_panes().await;
                            None
                        }
                    }
                    // Only a listing is missing, if anything: the other panes do not wait for it.
                    dying => {
                        self.workspace_service.boot_scan_finished().await;
                        self.judge_absent_panes().await;
                        if dying.is_none() && !self.recovery.awaits_listing() {
                            self.pane_records.forget_ends();
                            return;
                        }
                        self.wait_for_listing().await;
                        let restores = std::mem::take(&mut *self.recovery.unlisted.lock());
                        self.recovery.enqueue(restores);
                        dying.map(|dying| dying.input)
                    }
                };
                if input.is_some() {
                    *self.recovery.unwritten_records.lock() = input;
                }
                continue;
            };
            match written {
                Ok(()) => {}
                // A handover closed the files. If it is aborted they reopen here.
                Err(PaneStoreError::HandedOver) => {
                    #[cfg(feature = "test-support")]
                    self.recovery.awaiting_reopen.notify_one();
                    if self.spawn_owner_when_open().await.is_none() {
                        return;
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "Pane recovery is still not written");
                    // A record written elsewhere shows the disk takes writes again.
                    tokio::select! {
                        _ = changed.changed() => {}
                        () = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(MAX_WRITE_RETRY);
                }
            }
        }
    }

    /// Returns once the processes can be listed, or the daemon is stopping. Nothing tells when, so
    /// it asks with a growing delay.
    async fn wait_for_listing(&self) {
        let mut delay = FIRST_WRITE_RETRY;
        while !self.pane_records.is_stopping() {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_WRITE_RETRY);
            let listing = self.recovery.listing();
            let listed =
                ferryx_foundation::task::spawn_blocking(move || listing.get().is_ok()).await;
            if matches!(listed, Ok(true)) {
                return;
            }
            #[cfg(feature = "test-support")]
            self.recovery.listing_failed.notify_one();
        }
    }

    /// Stamps the records header, or keeps what is needed to try again.
    pub async fn open_pane_generation_or_defer(
        &self,
        pending: Arc<PendingGeneration>,
    ) -> Option<Generation> {
        // Any records write from here on stamps it first.
        self.pane_continuity.hold_generation(Arc::clone(&pending));
        match self.open_pane_generation_now(Arc::clone(&pending)).await {
            Ok(generation) => Some(generation),
            Err(error) => {
                tracing::warn!(%error, "Could not stamp the pane records; restoring nothing yet");
                *self.recovery.unopened.lock() = Some(pending);
                None
            }
        }
    }

    async fn open_pane_generation_now(
        &self,
        pending: Arc<PendingGeneration>,
    ) -> Result<Generation, PaneStoreError> {
        let store = Arc::clone(&self.pane_continuity);
        ferryx_foundation::task::spawn_blocking(move || store.stamp_held_generation()).await??;
        let generation = pending.generation();
        *self.recovery.unopened.lock() = None;
        if generation.gap != GenerationGap::None {
            tracing::warn!(gap = ?generation.gap, "An older daemon ran since the pane records were written");
        }
        let stamper = self.remote_sessions_stamper();
        // This daemon may have rewritten the sessions file while the header was still closed.
        stamper.stamp().await;
        ferryx_foundation::task::spawn(stamper.watch_draining_predecessors());
        Ok(generation)
    }

    /// Whether the panes of earlier daemons are still waiting to be looked at.
    pub(crate) fn recovery_unopened(&self) -> bool {
        self.recovery.unopened.lock().is_some()
    }

    /// Whether those panes are still missing from the records: not opened, or not planned.
    pub(crate) fn recovery_unplanned(&self) -> bool {
        self.recovery_unopened() || self.recovery.unwritten_records.lock().is_some()
    }

    /// Queues the waiting restores whose directory is there now and parks the others.
    async fn judge_absent_panes(&self) {
        let pending = std::mem::take(&mut *self.recovery.pending.lock());
        let hibernated = std::mem::take(&mut *self.recovery.absent_hibernated.lock());
        if pending.is_empty() && hibernated.is_empty() {
            return;
        }
        let records: Vec<PaneRecord> = hibernated
            .iter()
            .filter_map(|id| self.pane_records.get(id))
            .collect();
        let workspaces = Arc::clone(&self.workspace_service);
        let judged = ferryx_foundation::task::spawn_blocking(move || {
            let mut present = Vec::new();
            let mut missing = Vec::new();
            for queued in pending {
                match Self::pane_workspace(&workspaces, &queued.record) {
                    Workspace::Present => present.push(queued),
                    // Dropping the restore releases its claim.
                    Workspace::Missing(reason) => {
                        missing.push((queued.record.session_id.clone(), reason));
                    }
                }
            }
            for record in records {
                if let Workspace::Missing(reason) = Self::pane_workspace(&workspaces, &record) {
                    missing.push((record.session_id, reason));
                }
            }
            (present, missing)
        })
        .await;
        let (present, missing) = match judged {
            Ok(judged) => judged,
            Err(error) => {
                tracing::warn!(%error, "Checking absent pane directories failed");
                return;
            }
        };
        self.recovery.enqueue(present);
        if missing.is_empty() {
            return;
        }
        self.pane_records
            .record(move |file| {
                for (session_id, reason) in &missing {
                    let Some(record) = file.records.get_mut(session_id) else {
                        continue;
                    };
                    match record.state {
                        PaneState::Restoring => {
                            park(record, PaneContinuityState::Failed, reason);
                        }
                        PaneState::Hibernated => {
                            record.continuity = PaneContinuity {
                                state: PaneContinuityState::Failed,
                                reason: Some((*reason).into()),
                            };
                        }
                        _ => {}
                    }
                }
            })
            .await;
    }

    async fn write_layouts(&self) -> Result<(), PaneStoreError> {
        let store = Arc::clone(&self.pane_continuity);
        ferryx_foundation::task::spawn_blocking(move || rewrite_layouts(&store)).await??;
        self.layout_generation
            .send_modify(|value| *value = value.wrapping_add(1));
        Ok(())
    }

    /// Spawns a queued restore, which takes over the claim the plan holds for it.
    pub async fn spawn_queued_restore(
        &self,
        queued: QueuedRestore,
        options: crate::daemon::session_service::SpawnOptions,
    ) -> Result<String, crate::daemon::session_service::SpawnError> {
        let QueuedRestore {
            restore,
            record,
            startup,
            claim,
        } = queued;
        crate::daemon::session_service::RESTORE_CLAIM
            .scope(
                Mutex::new(claim),
                self.handle_restore_spawn(
                    restore,
                    &record.client_request_id,
                    &record.workspace_id,
                    options,
                    startup,
                ),
            )
            .await
    }
}
