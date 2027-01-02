//! The life of every daemon-owned pane, kept in `pane-records.v1.json`.
//!
//! A record that is not on disk yet (just spawned, or whose write failed) is held in memory and
//! written by the next change, so an exit or a close that arrives first applies to it and is not
//! lost. Paired proxy and SSH link panes are never recorded: their owner is another daemon.

use super::recovery::process_alive;
use super::store::{
    leaf_sessions, PaneContinuity, PaneContinuityStore, PaneKind, PaneLayouts, PaneProcess,
    PaneRecord, PaneRecords, PaneState, PaneStoreError, PaneTab,
};
use crate::daemon::protocol::{PaneContinuityState, TerminalStartup, MCP_REQUEST_PREFIX};
use crate::daemon::session_service::DaemonSessionService;
use crate::remote::machine_protocol::{SessionOpener, SharedLayout};
use crate::worktree::WorktreeIdentity;
use ferryx_foundation::agent_session::AgentProviderSession;
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch};

/// How long a `closed` or `exited` record is kept.
pub const ENDED_RECORD_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Most `closed` and `exited` records kept; the oldest go first.
pub const MAX_ENDED_RECORDS: usize = 2_000;
/// Size, cwd and agent changes are written at most once per this interval, and that long after the
/// activity that announced them.
const SYNC_INTERVAL: Duration = Duration::from_secs(1);
/// Longest time without a pass. Only for a pane that changes its directory while it prints and
/// reads nothing (a script between two quiet commands), and for a process listing that failed.
const SYNC_FALLBACK: Duration = Duration::from_secs(60);
const FIRST_RETRY: Duration = Duration::from_millis(200);
const MAX_RETRY: Duration = Duration::from_secs(30);

/// How long the desktop that opened a pane has to name it in a layout before any may show it. The
/// desktops wait as long (`PLACEMENT_GRACE_MS` in `layoutSync.ts`).
pub const TAB_GRACE_MS: u64 = 10_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// A daemon-initiated restore of a lost pane. Its spawn fails unless the record, with the attempt
/// count, is on disk.
#[derive(Debug, Clone)]
pub struct RestoreSpawn {
    /// The pre-allocated id of the replacement pane.
    pub session_id: String,
    /// The lost pane this one replaces.
    pub recovered_from: String,
    pub attempts: u32,
    pub continuity: PaneContinuity,
    /// What the pane's history says before the new program writes anything.
    pub notice: Option<String>,
    /// Optional persisted scrollback tail loaded from disk to preload before live output.
    pub preloaded_scrollback: Option<ferryx_terminal::scrollback_store::ScrollbackSnapshot>,
    /// The agent account a resumed conversation runs under.
    pub account_id: Option<String>,
}

/// What a successful local PTY spawn knows about its pane.
pub struct SpawnedPane<'a> {
    pub session_id: &'a str,
    pub workspace_id: &'a str,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: String,
    pub size: (u16, u16),
    pub client_request_id: &'a str,
    pub account_id: Option<String>,
    pub shell: Option<&'a str>,
    pub startup: Option<&'a TerminalStartup>,
    pub pid: Option<u32>,
    pub restore: Option<&'a RestoreSpawn>,
}

fn process_of(pid: u32) -> PaneProcess {
    PaneProcess {
        pid,
        start_time: ferryx_foundation::util::process_start_time(pid),
    }
}

impl SpawnedPane<'_> {
    /// Blocking: reads the process start time.
    pub fn into_record(self) -> PaneRecord {
        let (kind, agent_type, provider_session) = match self.startup {
            Some(
                TerminalStartup::AgentResume {
                    agent_type,
                    provider_session,
                    ..
                }
                | TerminalStartup::AgentContinue {
                    agent_type,
                    provider_session,
                    ..
                },
            ) => (
                PaneKind::Agent,
                Some(agent_type.clone()),
                Some(provider_session.clone()),
            ),
            _ => (PaneKind::Shell, None, None),
        };
        PaneRecord {
            session_id: self.session_id.to_string(),
            workspace_id: self.workspace_id.to_string(),
            worktree: self.worktree,
            cwd: self.cwd,
            cols: self.size.0,
            rows: self.size.1,
            kind,
            agent_type,
            provider_session,
            agent_ended_at_ms: None,
            remove_panes: false,
            account_id: self.account_id,
            shell: self
                .shell
                .map(str::trim)
                .filter(|shell| !shell.is_empty() && !shell.eq_ignore_ascii_case("default"))
                .map(str::to_owned),
            client_request_id: self.client_request_id.to_string(),
            tab: None,
            unclaimed: false,
            awaited_since_ms: None,
            processes: self.pid.map(process_of).into_iter().collect(),
            state: PaneState::Running,
            continuity: self
                .restore
                .map(|restore| restore.continuity.clone())
                .unwrap_or_default(),
            attempts: self.restore.map_or(0, |restore| restore.attempts),
            last_attempt_at_ms: self.restore.map(|_| now_ms()),
            replacement_id: None,
            recovered_from: self.restore.map(|restore| restore.recovered_from.clone()),
            exit_code: None,
            reason: None,
            updated_at_ms: now_ms(),
        }
    }
}

/// Whether a supervisor hub started the pane for its own work: it says so when it asks for one on
/// another machine, and its request ids do here.
pub(crate) fn is_background(record: &PaneRecord) -> bool {
    record.tab == Some(PaneTab::Background) || record.client_request_id.starts_with("hub-")
}

/// The current ids of the panes the documents of worktrees name. No window or phone shows the tabs of
/// the workspace-level document that desktops fill beside them.
pub(super) fn named_sessions(
    layouts: &PaneLayouts,
    records: &BTreeMap<String, PaneRecord>,
) -> HashSet<String> {
    layouts
        .seen_documents()
        .flat_map(leaf_sessions)
        .map(|id| current_id_in(records, id))
        .collect()
}

/// What the daemon currently sees of the agent in a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSighting {
    Unknown,
    /// The agent is the live foreground sighting.
    Live(String),
    /// The agent quit and left its shell behind.
    Left,
}

#[derive(Debug, Clone)]
pub struct PaneObservation {
    pub session_id: String,
    pub cwd: Option<String>,
    pub size: Option<(u16, u16)>,
    pub agent: AgentSighting,
    pub provider_session: Option<AgentProviderSession>,
    /// The live agent's own process, which can outlive the pane's shell.
    pub agent_process: Option<PaneProcess>,
}

/// Returns whether the record changed.
fn apply_observation(records: &mut BTreeMap<String, PaneRecord>, seen: &PaneObservation) -> bool {
    let Some(record) = records.get_mut(&seen.session_id) else {
        return false;
    };
    if !matches!(record.state, PaneState::Running | PaneState::Restoring) {
        return false;
    }
    let before = record.clone();
    if let Some(cwd) = &seen.cwd {
        record.cwd.clone_from(cwd);
    }
    if let Some((cols, rows)) = seen.size {
        record.cols = cols;
        record.rows = rows;
    }
    match &seen.agent {
        AgentSighting::Live(agent) => {
            if record.agent_type.as_deref().is_some_and(|previous| {
                !crate::terminal::foreground::same_agent_family(previous, agent)
            }) {
                record.provider_session = None;
            }
            // A new run after the agent ended has a conversation of its own.
            if record.agent_ended_at_ms.take().is_some() {
                record.provider_session = None;
            }
            record.kind = PaneKind::Agent;
            record.agent_type = Some(agent.clone());
        }
        AgentSighting::Left => {
            if record.kind == PaneKind::Agent {
                record.kind = PaneKind::Shell;
                record.agent_ended_at_ms = Some(now_ms());
            }
        }
        AgentSighting::Unknown => {}
    }
    if seen.agent != AgentSighting::Left {
        if let Some(provider) = &seen.provider_session {
            record.provider_session = Some(provider.clone());
        }
    }
    if let Some(process) = &seen.agent_process {
        if !record.processes.contains(process) {
            // The first entry is the pane's own child; one agent follows it.
            record.processes.truncate(1);
            record.processes.push(process.clone());
        }
    }
    let changed = *record != before;
    if changed {
        record.updated_at_ms = now_ms();
    }
    changed
}

/// The id that now stands for `id`, following replacements.
pub(super) fn current_id_in(records: &BTreeMap<String, PaneRecord>, id: &str) -> String {
    let mut current = id.to_string();
    let mut seen = HashSet::new();
    while seen.insert(current.clone()) {
        match records
            .get(&current)
            .and_then(|record| record.replacement_id.clone())
        {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

/// Puts the records held in memory over the stored ones. `closed` is final: a restore staged
/// after its pane was closed must not open it again.
fn overlay(records: &mut BTreeMap<String, PaneRecord>, held: BTreeMap<String, PaneRecord>) {
    for (id, record) in held {
        if records.get(&id).map(|stored| stored.state) != Some(PaneState::Closed) {
            records.insert(id, record);
        }
    }
}

/// Whether a restore or Retry made `id` out of `ancestor`, directly or through others.
fn descends_from(records: &BTreeMap<String, PaneRecord>, id: &str, ancestor: &str) -> bool {
    let mut current = id;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        match records
            .get(current)
            .and_then(|record| record.recovered_from.as_deref())
        {
            Some(previous) if previous == ancestor => return true,
            Some(previous) => current = previous,
            None => break,
        }
    }
    false
}

/// The id a close of `id` ends: it follows only the panes restored from this one, never a live
/// session that the pane was merely pointed at because it already ran the conversation.
pub(super) fn owned_id_in(records: &BTreeMap<String, PaneRecord>, id: &str) -> String {
    let mut current = id.to_string();
    let mut seen = HashSet::new();
    while seen.insert(current.clone()) {
        match records
            .get(&current)
            .and_then(|record| record.replacement_id.clone())
        {
            Some(next) if descends_from(records, &next, &current) => current = next,
            _ => break,
        }
    }
    current
}

/// Every recorded id that a change of `id`'s pane covers: the ids it replaced and the ids that
/// show it.
fn chain_of(records: &BTreeMap<String, PaneRecord>, id: &str) -> Vec<String> {
    let own = owned_id_in(records, id);
    records
        .keys()
        .filter(|key| {
            let mut current = (*key).clone();
            let mut seen = HashSet::new();
            while seen.insert(current.clone()) {
                if current == own {
                    return true;
                }
                match records
                    .get(&current)
                    .and_then(|record| record.replacement_id.clone())
                {
                    Some(next) => current = next,
                    None => break,
                }
            }
            false
        })
        .cloned()
        .collect()
}

/// Moves a pane to `target` (`Closing`, `Hibernated` or `Closed`) and returns the states it had.
fn set_state(
    records: &mut BTreeMap<String, PaneRecord>,
    id: &str,
    target: PaneState,
) -> Vec<(String, PaneState)> {
    let mut previous = Vec::new();
    for key in chain_of(records, id) {
        let Some(record) = records.get_mut(&key) else {
            continue;
        };
        let moves = if target == PaneState::Hibernated {
            record.state == PaneState::Running
        } else {
            record.state != target && record.state != PaneState::Closed
        };
        if !moves {
            continue;
        }
        previous.push((key, record.state));
        // The exit time of an exited pane stays, and `closed` keeps the time `closing` had.
        let finishes_close = record.state == PaneState::Closing && target == PaneState::Closed;
        if record.state != PaneState::Exited && !finishes_close {
            record.updated_at_ms = now_ms();
        }
        record.state = target;
    }
    previous
}

fn prune(records: &mut BTreeMap<String, PaneRecord>, now: u64) {
    let ended = |record: &PaneRecord| matches!(record.state, PaneState::Closed | PaneState::Exited);
    records.retain(|_, record| {
        !ended(record) || now.saturating_sub(record.updated_at_ms) <= ENDED_RECORD_RETENTION_MS
    });
    let mut oldest: Vec<(u64, String)> = records
        .iter()
        .filter(|(_, record)| ended(record))
        .map(|(id, record)| (record.updated_at_ms, id.clone()))
        .collect();
    let excess = oldest.len().saturating_sub(MAX_ENDED_RECORDS);
    oldest.sort();
    for (_, id) in oldest.into_iter().take(excess) {
        records.remove(&id);
    }
}

/// A `closing` or `hibernated` transition that is not settled yet.
#[must_use = "settle the ticket once the process is known to be gone or alive"]
pub struct PaneTicket {
    recorder: Arc<PaneRecorder>,
    session_id: String,
    target: PaneState,
    previous: Vec<(String, PaneState)>,
}

impl Drop for PaneTicket {
    fn drop(&mut self) {
        let mut transitions = self.recorder.transitions.lock();
        for (id, _) in &self.previous {
            if let Some(transition) = transitions.get_mut(id) {
                transition.tickets -= 1;
                if transition.tickets == 0 {
                    transitions.remove(id);
                }
            }
        }
    }
}

/// A pane with a `closing` or `hibernated` transition in flight.
#[derive(Default)]
struct Transition {
    tickets: usize,
    /// Code and time of a process end seen meanwhile.
    exit: Option<(Option<i32>, u64)>,
}

#[derive(Default)]
struct Retry {
    running: bool,
    /// Panes whose callback runs once their record is saved.
    waiting: Vec<(String, Box<dyn FnOnce() + Send>)>,
}

/// How long apart two bare-shell listings must be, so that an agent restarting itself or still
/// starting is not taken for one that quit.
pub const QUIT_CONFIRM: Duration = Duration::from_secs(10);

/// Panes whose agent was seen live while a listing showed their shell alone, and since when.
#[derive(Default)]
pub struct BareShells(BTreeMap<String, std::time::Instant>);

impl BareShells {
    /// Takes one listing of a pane; true once it has been bare for [`QUIT_CONFIRM`].
    pub fn observe(&mut self, session_id: &str, bare: bool, now: std::time::Instant) -> bool {
        if !bare {
            self.0.remove(session_id);
            return false;
        }
        let since = *self.0.entry(session_id.to_string()).or_insert(now);
        now.duration_since(since) >= QUIT_CONFIRM
    }
}

const AWAITING_EXIT: &str = "awaitingExit";

/// Marks a running pane whose restore waits for its processes to exit. The state stays
/// `Running`, so any daemon that reads the record judges it as a running one.
pub fn mark_awaiting_exit(record: &mut PaneRecord) {
    record.continuity = PaneContinuity {
        state: PaneContinuityState::Restoring,
        reason: Some(AWAITING_EXIT.into()),
    };
}

pub fn awaits_exit(record: &PaneRecord) -> bool {
    record.state == PaneState::Running && record.continuity.reason.as_deref() == Some(AWAITING_EXIT)
}

/// What clients see of `record`: a pane awaiting an exit is restoring.
pub fn client_view(mut record: PaneRecord) -> PaneRecord {
    if awaits_exit(&record) {
        record.state = PaneState::Restoring;
        record.continuity.reason = None;
    }
    record
}

/// The `processes` a close may end: none that a live pane holds.
pub fn endable(processes: Vec<PaneProcess>, live: &[PaneProcess]) -> Vec<PaneProcess> {
    processes
        .into_iter()
        .filter(|process| !live.contains(process))
        .collect()
}

/// Applies the pane transitions to the store.
pub struct PaneRecorder {
    bare_shells: Mutex<BareShells>,
    store: Arc<PaneContinuityStore>,
    /// Records, or newer versions of records, that are not on disk yet. Never held across I/O.
    unsaved: Mutex<BTreeMap<String, PaneRecord>>,
    /// Panes whose process this daemon saw end, so no plan brings them back. `None` once every
    /// pane is planned: from then on a recorded exit is final anyway.
    ended_here: Mutex<Option<HashSet<String>>>,
    stopping: AtomicBool,
    retry: Mutex<Retry>,
    /// Process listings taken by the record sync.
    #[cfg(feature = "test-support")]
    listings: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Passes of the record sync begun and ended.
    #[cfg(feature = "test-support")]
    passes: watch::Sender<(usize, usize)>,
    /// Lives as long as the tickets. Changed only under the store's writer or on ticket drop.
    transitions: Mutex<BTreeMap<String, Transition>>,
    changed: watch::Sender<u64>,
    /// The role panes the hub resumes itself ([`Self::hub_resumes`]).
    role_panes: crate::daemon::role_panes::RolePanes,
    /// The panes a task is giving a tab ([`Self::begin_placing`]).
    placing: Mutex<HashSet<String>>,
    /// The worktree key of the document that showed a pane which waits for a tab again.
    last_shown: Mutex<HashMap<String, String>>,
}

/// One task's turn to give a pane a tab.
pub(super) struct PlacingTurn {
    recorder: Weak<PaneRecorder>,
    pub(super) session_id: String,
}

impl Drop for PlacingTurn {
    fn drop(&mut self) {
        if let Some(recorder) = self.recorder.upgrade() {
            recorder.placing.lock().remove(&self.session_id);
            // It has a tab by now, or was closed while it waited.
            recorder.last_shown.lock().remove(&self.session_id);
        }
    }
}

impl PaneRecorder {
    pub fn new(
        store: Arc<PaneContinuityStore>,
        role_panes: crate::daemon::role_panes::RolePanes,
    ) -> Self {
        Self {
            bare_shells: Mutex::default(),
            store,
            role_panes,
            placing: Mutex::default(),
            last_shown: Mutex::default(),
            unsaved: Mutex::new(BTreeMap::new()),
            ended_here: Mutex::new(Some(HashSet::new())),
            stopping: AtomicBool::new(false),
            retry: Mutex::new(Retry::default()),
            #[cfg(feature = "test-support")]
            listings: Default::default(),
            #[cfg(feature = "test-support")]
            passes: watch::channel((0, 0)).0,
            transitions: Mutex::new(BTreeMap::new()),
            changed: watch::channel(0).0,
        }
    }

    /// Whether the hub's resume owns pane `session_id` (a supervisor, channel or job pane). Such
    /// a pane never gets a record, so no recovery path here plans, restores, parks or offers to
    /// retry it, and its layout leaf waits for the hub's resume under the same id. Blocking.
    pub fn hub_resumes(&self, session_id: &str) -> bool {
        self.role_panes.holds(session_id)
    }

    /// [`Self::hub_resumes`] for every pane. Blocking.
    pub(super) fn hub_resumed_ids(&self) -> HashSet<String> {
        self.role_panes.session_ids()
    }

    /// Ticks after each completed transition.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn tick(&self) {
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub(super) fn view(&self) -> BTreeMap<String, PaneRecord> {
        let mut records = self.store.records().records.clone();
        overlay(&mut records, self.unsaved.lock().clone());
        records
    }

    pub fn get(&self, session_id: &str) -> Option<PaneRecord> {
        let unsaved = self.unsaved.lock().get(session_id).cloned();
        match self.store.records().records.get(session_id) {
            Some(stored) if stored.state == PaneState::Closed => Some(stored.clone()),
            stored => unsaved.or_else(|| stored.cloned()),
        }
    }

    pub fn current_id(&self, session_id: &str) -> String {
        current_id_in(&self.view(), session_id)
    }

    /// See [`owned_id_in`].
    pub(crate) fn closable_id(&self, session_id: &str) -> String {
        owned_id_in(&self.view(), session_id)
    }

    /// Whether `session_id` is the pane that stands for an earlier, lost one.
    pub(crate) fn was_replacement(&self, session_id: &str) -> bool {
        self.view()
            .values()
            .any(|record| record.replacement_id.as_deref() == Some(session_id))
    }

    /// The ids of a workspace's panes that have not ended.
    pub fn open_ids_of(&self, workspace_id: &str) -> Vec<String> {
        self.view()
            .into_values()
            .filter(|record| {
                record.workspace_id == workspace_id
                    && !matches!(record.state, PaneState::Closed | PaneState::Exited)
            })
            .map(|record| record.session_id)
            .collect()
    }

    /// Open hidden (`Background`) pane records and their recorded working directories, including
    /// panes waiting for restore without a running process.
    pub fn open_background_panes(&self) -> Vec<(String, std::path::PathBuf)> {
        self.view()
            .into_values()
            .filter(|record| {
                is_background(record)
                    && !matches!(record.state, PaneState::Closed | PaneState::Exited)
            })
            .map(|record| (record.session_id, std::path::PathBuf::from(record.cwd)))
            .collect()
    }

    /// Whether a close already claimed the pane a restore would replace.
    pub fn restore_cancelled(&self, recovered_from: &str) -> bool {
        self.get(recovered_from)
            .is_some_and(|record| matches!(record.state, PaneState::Closing | PaneState::Closed))
    }

    pub fn is_unsaved(&self, session_id: &str) -> bool {
        self.unsaved.lock().contains_key(session_id)
    }

    /// [`Self::stage`] for a pane a spawn just opened. One that takes the place of a recorded pane
    /// keeps how that one stood to the layouts. `opener` is `None` for a desktop.
    pub fn stage_spawned(&self, mut record: PaneRecord, opener: Option<SessionOpener>) {
        let replaced = self.get(&record.session_id);
        record.unclaimed = replaced.as_ref().map_or_else(
            || {
                opener == Some(SessionOpener::Viewer)
                    || record.client_request_id.starts_with(MCP_REQUEST_PREFIX)
            },
            |replaced| replaced.unclaimed,
        );
        record.awaited_since_ms = replaced
            .as_ref()
            .map_or_else(|| Some(now_ms()), |replaced| replaced.awaited_since_ms);
        record.tab = match replaced {
            Some(replaced) => replaced.tab,
            None if opener == Some(SessionOpener::Supervisor) || is_background(&record) => {
                Some(PaneTab::Background)
            }
            // An SSH project's documents are kept here only for a machine without Ferryx, and a
            // desktop places what it opens there itself.
            None if opener.is_none() && crate::ssh::projects::is_remote(&record.workspace_id) => {
                None
            }
            None => Some(PaneTab::Awaited),
        };
        self.stage(record);
    }

    /// Holds a new record in memory; [`Self::flush_blocking`] or any later change writes it. A
    /// pane the hub resumes gets none. Blocking.
    pub fn stage(&self, record: PaneRecord) {
        if self.hub_resumes(&record.session_id) {
            return;
        }
        self.unsaved
            .lock()
            .insert(record.session_id.clone(), record);
    }

    /// Drops a record that was never written, for a spawn that failed.
    pub fn discard(&self, session_id: &str) {
        self.unsaved.lock().remove(session_id);
    }

    fn apply_blocking<R>(
        &self,
        change: impl FnOnce(&mut PaneRecords) -> R,
    ) -> Result<R, PaneStoreError> {
        let mut included = BTreeMap::new();
        let Ok(value) = self.store.update_records_blocking(|file| {
            included = self.unsaved.lock().clone();
            overlay(&mut file.records, included.clone());
            let value = change(file);
            prune(&mut file.records, now_ms());
            Ok::<_, Infallible>(value)
        })?;
        self.unsaved
            .lock()
            .retain(|id, record| included.get(id) != Some(&*record));
        self.tick();
        Ok(value)
    }

    /// Blocking: writes what is held in memory.
    pub fn flush_blocking(&self) -> Result<(), PaneStoreError> {
        self.apply_blocking(|_| ())
    }

    pub(super) async fn apply<R: Send + 'static>(
        self: &Arc<Self>,
        change: impl FnOnce(&mut PaneRecords) -> R + Send + 'static,
    ) -> Result<R, PaneStoreError> {
        let recorder = Arc::clone(self);
        ferryx_foundation::task::spawn_blocking(move || recorder.apply_blocking(change)).await?
    }

    /// Blocking: keeps the outcome of a change that could not be written, for the next write.
    fn keep_unsaved(&self, change: impl FnOnce(&mut PaneRecords)) {
        // No write may commit between reading the records and keeping the result: a stale copy
        // would later overwrite it.
        self.store.with_records_held(|committed| {
            let mut unsaved = self.unsaved.lock();
            let mut next = committed.clone();
            next.records.extend(unsaved.clone());
            let before = next.records.clone();
            change(&mut next);
            for (id, record) in next.records {
                if unsaved.contains_key(&id) || before.get(&id) != Some(&record) {
                    unsaved.insert(id, record);
                }
            }
        });
    }

    /// [`Self::try_record`] for callers with nothing to report a failure to.
    pub(super) async fn record(
        self: &Arc<Self>,
        change: impl Fn(&mut PaneRecords) + Clone + Send + 'static,
    ) {
        // The failure is logged there and the change retried.
        drop(self.try_record(change).await);
    }

    /// Writes a change that must not be lost: a refused or failed write is kept and retried. A
    /// handover that commits leaves the writes closed for good, so this daemon never writes it.
    async fn try_record(
        self: &Arc<Self>,
        change: impl Fn(&mut PaneRecords) + Clone + Send + 'static,
    ) -> Result<(), PaneStoreError> {
        let Err(error) = self.apply(change.clone()).await else {
            return Ok(());
        };
        tracing::warn!(%error, "Could not write a pane record; keeping it");
        let recorder = Arc::clone(self);
        ferryx_foundation::task::spawn_blocking(move || recorder.keep_unsaved(change)).await?;
        self.tick();
        self.start_retry(&mut self.retry.lock());
        Err(error)
    }

    #[cfg(feature = "test-support")]
    pub fn listings_taken(&self) -> usize {
        self.listings.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The passes of [`DaemonSessionService::spawn_pane_record_sync`] begun and ended.
    #[cfg(feature = "test-support")]
    pub fn sync_passes(&self) -> watch::Receiver<(usize, usize)> {
        self.passes.subscribe()
    }

    #[cfg(feature = "test-support")]
    pub fn retry_waiters(&self) -> usize {
        self.retry.lock().waiting.len()
    }

    /// Runs `saved` once the pane's record is on disk. One task retries for every waiting pane.
    pub fn retry_until_saved(
        self: &Arc<Self>,
        session_id: String,
        saved: impl FnOnce() + Send + 'static,
    ) {
        let mut retry = self.retry.lock();
        retry.waiting.push((session_id, Box::new(saved)));
        self.start_retry(&mut retry);
    }

    /// Starts the one retry task unless it runs already.
    fn start_retry(self: &Arc<Self>, retry: &mut Retry) {
        if std::mem::replace(&mut retry.running, true) {
            return;
        }
        let recorder = Arc::clone(self);
        ferryx_foundation::task::spawn(async move {
            let mut delay = FIRST_RETRY;
            loop {
                let ready = {
                    let mut retry = recorder.retry.lock();
                    let (waiting, ready): (Vec<_>, Vec<_>) = std::mem::take(&mut retry.waiting)
                        .into_iter()
                        .partition(|(id, _)| recorder.is_unsaved(id));
                    retry.waiting = waiting;
                    ready
                };
                if !ready.is_empty() {
                    for (_, saved) in ready {
                        saved();
                    }
                    recorder.tick();
                }
                {
                    let mut retry = recorder.retry.lock();
                    if retry.waiting.is_empty() && recorder.unsaved.lock().is_empty() {
                        retry.running = false;
                        return;
                    }
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY);
                // Writes closed by a handover reopen when it fails, and only then.
                recorder.store.writes_open().await;
                if let Err(error) = recorder.apply(|_| ()).await {
                    tracing::debug!(%error, "Pane records still not saved");
                }
            }
        });
    }

    /// Later PTY exits do not change records; nothing is written.
    pub(crate) fn stop_recording_exits(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// The daemon entered shutdown: later PTY exits do not change records.
    pub async fn mark_stopping(self: &Arc<Self>) {
        self.stopping.store(true, Ordering::Release);
        let now = now_ms();
        match self
            .apply(move |file| {
                file.header.stopping = true;
                file.header.stopping_at_ms = Some(now);
            })
            .await
        {
            Ok(()) | Err(PaneStoreError::HandedOver) => {}
            Err(error) => tracing::warn!(%error, "Could not write the shutdown marker"),
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Remembers an end that is final although recovery may not be planned yet. One during a
    /// shutdown is left to the next start.
    pub fn note_end(&self, session_id: &str, relinquished: bool) {
        if !relinquished && !self.is_stopping() {
            if let Some(ended) = self.ended_here.lock().as_mut() {
                ended.insert(session_id.to_owned());
            }
        }
    }

    pub(super) fn ended_here(&self, session_id: &str) -> bool {
        self.ended_here
            .lock()
            .as_ref()
            .is_some_and(|ended| ended.contains(session_id))
    }

    /// Recovery has judged every pane; nothing asks which ended meanwhile any more.
    pub(super) fn forget_ends(&self) {
        *self.ended_here.lock() = None;
    }

    /// The pane's PTY output ended. A relinquished PTY still runs under a successor daemon.
    pub async fn process_ended(
        self: &Arc<Self>,
        session_id: &str,
        code: Option<i32>,
        relinquished: bool,
    ) {
        self.note_end(session_id, relinquished);
        if !relinquished && !self.stopping.load(Ordering::Acquire) {
            let recorder = Arc::clone(self);
            let id = session_id.to_string();
            let now = now_ms();
            self.record(move |file| {
                // Read under the store's writer: a shutdown that started meanwhile wins.
                if recorder.stopping.load(Ordering::Acquire) {
                    return;
                }
                let Some(record) = file.records.get_mut(&id) else {
                    return;
                };
                if record.state == PaneState::Running {
                    record.state = PaneState::Exited;
                    record.exit_code = code;
                    record.updated_at_ms = now;
                } else if let Some(transition) = recorder.transitions.lock().get_mut(&id) {
                    // A transition that fails has to end `exited`, not `running`.
                    transition.exit = Some((code, now));
                }
            })
            .await;
        }
        self.tick();
    }

    /// Writes `closing` or `hibernated` before the process is ended. Fails, changing nothing,
    /// when a record that is on disk cannot be updated.
    pub async fn begin(
        self: &Arc<Self>,
        session_id: &str,
        target: PaneState,
    ) -> Result<PaneTicket, PaneStoreError> {
        let id = session_id.to_string();
        let recorder = Arc::clone(self);
        // The ticket is built under the writer, with the registration: whatever discards it (a
        // failed write, a caller that went away) also unregisters.
        match self
            .apply(move |file| recorder.enter(&mut file.records, &id, target))
            .await
        {
            Ok(ticket) => Ok(ticket),
            // The successor owns the records now.
            Err(PaneStoreError::HandedOver) => Ok(PaneTicket {
                recorder: Arc::clone(self),
                session_id: session_id.to_string(),
                target,
                previous: Vec::new(),
            }),
            Err(error) => {
                let committed = self.store.records();
                if chain_of(&self.view(), session_id)
                    .iter()
                    .any(|id| committed.records.contains_key(id))
                {
                    return Err(error);
                }
                // Nothing on disk could bring this pane back.
                let mut unsaved = self.unsaved.lock();
                Ok(Arc::clone(self).enter(&mut unsaved, session_id, target))
            }
        }
    }

    /// [`set_state`], registering the moved panes so that their process end is remembered.
    fn enter(
        self: Arc<Self>,
        records: &mut BTreeMap<String, PaneRecord>,
        id: &str,
        target: PaneState,
    ) -> PaneTicket {
        let previous = set_state(records, id, target);
        {
            let mut transitions = self.transitions.lock();
            for (key, _) in &previous {
                transitions.entry(key.clone()).or_default().tickets += 1;
            }
        }
        PaneTicket {
            recorder: self,
            session_id: id.to_string(),
            target,
            previous,
        }
    }

    /// Finishes a transition. `alive` means it failed: the pane gets its old state back, or
    /// `exited` when its process ended meanwhile. A close that succeeded closes the pane whatever
    /// another close of it did.
    pub async fn settle(self: &Arc<Self>, ticket: PaneTicket, alive: bool) {
        let target = ticket.target;
        let previous = ticket.previous.clone();
        let closed = !alive && target == PaneState::Closing;
        if !closed && (!alive || previous.is_empty()) {
            return;
        }
        let recorder = Arc::clone(self);
        let session_id = ticket.session_id.clone();
        self.record(move |file| {
            if closed {
                set_state(&mut file.records, &session_id, PaneState::Closed);
                return;
            }
            let transitions = recorder.transitions.lock();
            for (id, state) in &previous {
                let Some(record) = file.records.get_mut(id) else {
                    continue;
                };
                if record.state != target {
                    continue;
                }
                let exit = transitions.get(id).and_then(|transition| transition.exit);
                match exit {
                    Some((code, ended_at)) if *state == PaneState::Running => {
                        record.state = PaneState::Exited;
                        record.exit_code = code;
                        record.updated_at_ms = ended_at;
                    }
                    _ => record.state = *state,
                }
            }
        })
        .await;
        // Held until here: the write above reads what the ticket keeps registered.
        drop(ticket);
    }

    /// Runs `close` between `closing` and its outcome on a task of its own, so a caller that goes
    /// away cannot leave a live pane `closing`.
    pub async fn closing<F>(
        self: &Arc<Self>,
        session_id: &str,
        close: F,
        alive: impl FnOnce(&F::Output) -> bool + Send + 'static,
    ) -> Result<F::Output, PaneStoreError>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let recorder = Arc::clone(self);
        let id = session_id.to_string();
        ferryx_foundation::task::spawn(async move {
            let ticket = recorder.begin(&id, PaneState::Closing).await?;
            let outcome = close.await;
            let alive = alive(&outcome);
            recorder.settle(ticket, alive).await;
            Ok::<_, PaneStoreError>(outcome)
        })
        .await?
    }

    /// Closes a pane that has no process here.
    pub async fn close_absent(self: &Arc<Self>, session_id: &str) -> Result<(), PaneStoreError> {
        self.closing(session_id, async {}, |_| false).await
    }

    /// Marks every pane in `session_ids` as `Closing` in a single atomic store commit (one disk
    /// write / fsync batch instead of `N` sequential commits).
    pub async fn begin_closing_many(
        self: &Arc<Self>,
        session_ids: &[String],
    ) -> Vec<(String, Result<PaneTicket, String>)> {
        if session_ids.is_empty() {
            return Vec::new();
        }
        let ids: Vec<String> = session_ids.to_vec();
        let ids_for_apply = ids.clone();
        let recorder = Arc::clone(self);
        match self
            .apply(move |file| {
                ids_for_apply
                    .into_iter()
                    .map(|id| {
                        let ticket =
                            Arc::clone(&recorder).enter(&mut file.records, &id, PaneState::Closing);
                        (id, ticket)
                    })
                    .collect::<Vec<_>>()
            })
            .await
        {
            Ok(tickets) => tickets
                .into_iter()
                .map(|(id, ticket)| (id, Ok(ticket)))
                .collect(),
            Err(PaneStoreError::HandedOver) => ids
                .into_iter()
                .map(|id| {
                    (
                        id.clone(),
                        Ok(PaneTicket {
                            recorder: Arc::clone(self),
                            session_id: id,
                            target: PaneState::Closing,
                            previous: Vec::new(),
                        }),
                    )
                })
                .collect(),
            Err(error) => {
                let err_msg = error.to_string();
                let committed = self.store.records();
                let view = self.view();
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if chain_of(&view, &id)
                        .iter()
                        .any(|chain_id| committed.records.contains_key(chain_id))
                    {
                        out.push((id, Err(err_msg.clone())));
                    } else {
                        let mut unsaved = self.unsaved.lock();
                        let ticket = Arc::clone(self).enter(&mut unsaved, &id, PaneState::Closing);
                        out.push((id, Ok(ticket)));
                    }
                }
                out
            }
        }
    }

    /// Settles a batch of `closing` transitions in a single atomic store commit (one disk write /
    /// fsync batch instead of `N` sequential commits).
    pub async fn settle_closing_many(self: &Arc<Self>, outcomes: Vec<(PaneTicket, bool)>) {
        if outcomes.is_empty() {
            return;
        }
        let work: Vec<(String, PaneState, Vec<(String, PaneState)>, bool)> = outcomes
            .iter()
            .filter_map(|(ticket, alive)| {
                let closed = !*alive && ticket.target == PaneState::Closing;
                if !closed && (!*alive || ticket.previous.is_empty()) {
                    return None;
                }
                Some((
                    ticket.session_id.clone(),
                    ticket.target,
                    ticket.previous.clone(),
                    closed,
                ))
            })
            .collect();
        if work.is_empty() {
            drop(outcomes);
            return;
        }
        let recorder = Arc::clone(self);
        self.record(move |file| {
            let transitions = recorder.transitions.lock();
            for (session_id, target, previous, closed) in &work {
                if *closed {
                    set_state(&mut file.records, session_id, PaneState::Closed);
                    continue;
                }
                for (id, state) in previous {
                    let Some(record) = file.records.get_mut(id) else {
                        continue;
                    };
                    if record.state != *target {
                        continue;
                    }
                    let exit = transitions.get(id).and_then(|transition| transition.exit);
                    match exit {
                        Some((code, ended_at)) if *state == PaneState::Running => {
                            record.state = PaneState::Exited;
                            record.exit_code = code;
                            record.updated_at_ms = ended_at;
                        }
                        _ => record.state = *state,
                    }
                }
            }
        })
        .await;
        // Held until here: the write above reads what the tickets keep registered.
        drop(outcomes);
    }

    /// Runs `close` for every item in `items` between a single batched `begin_closing_many` commit
    /// and a single batched `settle_closing_many` commit, executing closes with bounded concurrency
    /// on a spawned task so a cancelled caller cannot leave live panes stuck in `Closing`.
    pub async fn closing_many<T, F, R>(
        self: &Arc<Self>,
        items: Vec<(String, T)>,
        concurrency: usize,
        close: impl Fn(String, T) -> F + Send + Sync + 'static,
        alive: impl Fn(&R) -> bool + Send + Sync + 'static,
    ) -> Result<Vec<(String, Result<R, String>)>, PaneStoreError>
    where
        T: Send + 'static,
        F: std::future::Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        use futures_util::stream::{self, StreamExt};

        let recorder = Arc::clone(self);
        let close = Arc::new(close);
        let alive = Arc::new(alive);
        ferryx_foundation::task::spawn(async move {
            let ids: Vec<String> = items.iter().map(|(id, _)| id.clone()).collect();
            let begun = recorder.begin_closing_many(&ids).await;
            let total = items.len();
            let mut results: Vec<Option<(String, Result<R, String>)>> =
                (0..total).map(|_| None).collect();
            let mut ready = Vec::with_capacity(total);
            for (idx, ((id, payload), (_, ticket_res))) in
                items.into_iter().zip(begun.into_iter()).enumerate()
            {
                match ticket_res {
                    Ok(ticket) => ready.push((idx, id, payload, ticket)),
                    Err(err) => results[idx] = Some((id, Err(err))),
                }
            }
            let completed: Vec<(usize, String, PaneTicket, bool, R)> = stream::iter(ready)
                .map(|(idx, id, payload, ticket)| {
                    let close = Arc::clone(&close);
                    let alive = Arc::clone(&alive);
                    async move {
                        let outcome = close(id.clone(), payload).await;
                        let is_alive = alive(&outcome);
                        (idx, id, ticket, is_alive, outcome)
                    }
                })
                .buffer_unordered(concurrency.max(1))
                .collect()
                .await;
            let mut tickets_to_settle = Vec::with_capacity(completed.len());
            for (idx, id, ticket, is_alive, outcome) in completed {
                tickets_to_settle.push((ticket, is_alive));
                results[idx] = Some((id, Ok(outcome)));
            }
            recorder.settle_closing_many(tickets_to_settle).await;
            results.into_iter().flatten().collect()
        })
        .await
        .map_err(PaneStoreError::Task)
    }

    /// Closes the ended panes of a removed workspace, so a start that sees them ended by a shutdown
    /// does not bring them back.
    pub(crate) async fn close_exited_of(
        self: &Arc<Self>,
        workspace_id: &str,
    ) -> Result<(), PaneStoreError> {
        let workspace = workspace_id.to_string();
        self.apply(move |file| {
            for record in file.records.values_mut() {
                if record.workspace_id == workspace && record.state == PaneState::Exited {
                    record.state = PaneState::Closed;
                }
            }
        })
        .await
    }

    /// Marks panes closed with `removePanes`, so a late layout put cannot bring a leaf back.
    pub(crate) async fn mark_remove_panes(self: &Arc<Self>, session_ids: Vec<String>) {
        self.record(move |file| {
            for session_id in &session_ids {
                if let Some(record) = file.records.get_mut(session_id) {
                    record.remove_panes = true;
                }
            }
        })
        .await;
    }

    /// The layout of a worktree names these panes: none of them waits for a tab any more, also after
    /// it is closed. Nobody is shown those of the workspace-level one.
    pub(crate) async fn mark_named(self: &Arc<Self>, layout: &SharedLayout) {
        if layout.worktree_key.is_none() {
            return;
        }
        let named = leaf_sessions(layout).into_iter().map(str::to_owned);
        self.stop_awaiting(named.collect()).await;
    }

    /// The panes have a tab, or never get one from here.
    pub(super) async fn stop_awaiting(self: &Arc<Self>, mut named: BTreeSet<String>) {
        self.last_shown.lock().retain(|id, _| !named.contains(id));
        let awaited = |record: &PaneRecord| record.tab == Some(PaneTab::Awaited);
        named.retain(|id| self.get(id).as_ref().is_some_and(awaited));
        if named.is_empty() {
            return;
        }
        self.record(move |file| {
            for id in &named {
                if let Some(record) = file.records.get_mut(id) {
                    if record.tab == Some(PaneTab::Awaited) {
                        record.tab = None;
                    }
                }
            }
        })
        .await;
    }

    /// Whom a pane that another agent starts belongs to: one of a supervisor's role pane or
    /// worker is hidden with it (`Background`), even though a role pane has no continuity record.
    pub fn opener_below(&self, parent: Option<&str>) -> SessionOpener {
        let background = parent.is_some_and(|parent| {
            self.hub_resumes(parent)
                || self
                    .get(parent)
                    .is_some_and(|record| is_background(&record))
        });
        if background {
            SessionOpener::Supervisor
        } else {
            SessionOpener::Viewer
        }
    }

    /// The running panes that a layout still has to show.
    pub(crate) fn awaiting_tabs(&self) -> Vec<String> {
        self.view()
            .into_values()
            .filter(|record| {
                record.tab == Some(PaneTab::Awaited) && record.state == PaneState::Running
            })
            .map(|record| record.session_id)
            .collect()
    }

    /// The running panes a person may open that no layout document names, although none is known to
    /// wait for a tab. Blocking.
    pub(super) fn untabbed(&self) -> Vec<PaneRecord> {
        let records = self.view();
        let named = named_sessions(&self.store.layouts(), &records);
        let hub_resumes = self.hub_resumed_ids();
        records
            .into_values()
            .filter(|record| {
                record.tab.is_none()
                    && record.state == PaneState::Running
                    && !record.remove_panes
                    && !is_background(record)
                    && !awaits_exit(record)
                    && !hub_resumes.contains(&record.session_id)
                    && !named.contains(&record.session_id)
            })
            .collect()
    }

    /// The worktree key of the document that last showed a pane which waits for a tab again.
    pub(super) fn last_shown(&self, session_id: &str) -> Option<String> {
        self.last_shown.lock().get(session_id).cloned()
    }

    #[cfg(feature = "test-support")]
    pub fn last_shown_count(&self) -> usize {
        self.last_shown.lock().len()
    }

    /// From now on a layout has to show these panes again, the one of `last_shown` where known.
    pub(super) async fn await_tabs(
        self: &Arc<Self>,
        session_ids: Vec<String>,
        last_shown: HashMap<String, String>,
    ) {
        self.last_shown.lock().extend(last_shown);
        self.record(move |file| {
            for session_id in &session_ids {
                let untabbed = file.records.get_mut(session_id).filter(|record| {
                    record.tab.is_none()
                        && record.state == PaneState::Running
                        && !record.remove_panes
                });
                if let Some(record) = untabbed {
                    record.tab = Some(PaneTab::Awaited);
                    record.awaited_since_ms = Some(now_ms());
                }
            }
        })
        .await;
    }

    /// `None` while another task gives the pane its tab.
    pub(super) fn begin_placing(self: &Arc<Self>, session_id: &str) -> Option<PlacingTurn> {
        self.placing
            .lock()
            .insert(session_id.to_owned())
            .then(|| PlacingTurn {
                recorder: Arc::downgrade(self),
                session_id: session_id.to_owned(),
            })
    }

    /// Whether a layout still has to show the pane.
    pub(crate) fn awaits_tab(&self, session_id: &str) -> bool {
        self.get(session_id)
            .is_some_and(|record| record.tab == Some(PaneTab::Awaited))
    }

    /// An error means the observations are not on disk yet; they are kept and retried. Observations
    /// that say what the records already hold cost no write and wake nobody.
    pub async fn observe(
        self: &Arc<Self>,
        observations: Vec<PaneObservation>,
    ) -> Result<(), PaneStoreError> {
        let mut held = self.view();
        if !observations
            .iter()
            .any(|seen| apply_observation(&mut held, seen))
        {
            return Ok(());
        }
        self.try_record(move |file| {
            for seen in &observations {
                apply_observation(&mut file.records, seen);
            }
        })
        .await
    }

    /// Starts the attempt count again for restored panes that have lasted long enough. Returns how
    /// long until the next one has.
    pub async fn forgive_survivors(self: &Arc<Self>, now_ms: u64) -> Option<Duration> {
        // How much longer a restored pane has to last.
        let remaining = move |record: &PaneRecord| {
            let started = record
                .last_attempt_at_ms
                .filter(|_| record.state == PaneState::Running && record.attempts > 0)?;
            Some(super::recovery::SURVIVAL_MS.saturating_sub(now_ms.saturating_sub(started)))
        };
        let records = self.store.records();
        let waits = || records.records.values().filter_map(remaining);
        if waits().any(|left| left == 0) {
            self.record(move |file| {
                for record in file.records.values_mut() {
                    if remaining(record) == Some(0) {
                        record.attempts = 0;
                    }
                }
            })
            .await;
        }
        waits()
            .filter(|left| *left > 0)
            .min()
            .map(Duration::from_millis)
    }

    /// Records panes this daemon took over from its predecessor. An existing record keeps its
    /// continuity mark, and a closed or exited one stays that way. A pane the hub resumes gets
    /// none.
    pub async fn adopt(self: &Arc<Self>, panes: Vec<PaneRecord>) {
        if panes.is_empty() {
            return;
        }
        let recorder = Arc::clone(self);
        self.record(move |file| {
            for pane in &panes {
                if recorder.hub_resumes(&pane.session_id) {
                    continue;
                }
                match file.records.get_mut(&pane.session_id) {
                    None => {
                        file.records.insert(pane.session_id.clone(), pane.clone());
                    }
                    Some(record) => {
                        if matches!(record.state, PaneState::Closed | PaneState::Exited) {
                            continue;
                        }
                        record.state = PaneState::Running;
                        record.processes.clone_from(&pane.processes);
                    }
                }
            }
        })
        .await;
    }
}

impl DaemonSessionService {
    /// Spawns the replacement of a lost pane. No PTY is left when its record cannot be saved or
    /// the lost pane was closed meanwhile.
    pub async fn handle_restore_spawn(
        &self,
        mut restore: RestoreSpawn,
        client_request_id: &str,
        workspace_id: &str,
        options: crate::daemon::session_service::SpawnOptions,
        startup: Option<TerminalStartup>,
    ) -> Result<String, crate::daemon::session_service::SpawnError> {
        if restore.preloaded_scrollback.is_none() && self.scrollback_persistence_enabled() {
            restore.preloaded_scrollback = self.load_restored_scrollback(&restore).await;
        }
        let session_id = restore.session_id.clone();
        crate::daemon::session_service::RESTORE_SPAWN
            .scope(
                restore,
                self.handle_spawn_requested(
                    client_request_id,
                    workspace_id,
                    options,
                    startup,
                    Some(session_id),
                ),
            )
            .await
    }

    /// The `continuity` of a session row. `None` for a pane without a record here (paired
    /// proxies, SSH links), which leaves it on the client's own recovery path.
    pub fn pane_continuity_of(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::PaneContinuity> {
        let Some(record) = self.pane_records.get(session_id) else {
            return self.recovery.orphan_continuity(session_id);
        };
        let not_saved = self.session_metadata.try_read().is_some_and(|table| {
            table
                .get(session_id)
                .is_some_and(|meta| meta.continuity_not_saved)
        });
        let saved = !not_saved
            && self
                .pane_continuity
                .records()
                .records
                .contains_key(session_id);
        let restorable = matches!(
            record.state,
            PaneState::Running
                | PaneState::Hibernated
                | PaneState::Restoring
                | PaneState::NotRunning
        ) && super::recovery::resumable(&record)
            && record.continuity.reason.as_deref()
                != Some(super::recovery::REASON_AGENT_NOT_RESUMABLE);
        let background = is_background(&record);
        let awaited = record.tab == Some(PaneTab::Awaited) && record.state == PaneState::Running;
        Some(crate::daemon::protocol::PaneContinuity {
            state: record.continuity.state,
            owned: saved && restorable,
            recovered_from: record.recovered_from,
            awaits_tab_in: (awaited && !background).then_some(record.workspace_id),
            unclaimed: awaited
                && !background
                && (record.unclaimed
                    || record
                        .awaited_since_ms
                        .and_then(|since| now_ms().checked_sub(since))
                        // No start, or one after now: the clock was set back.
                        .is_none_or(|age| age >= TAB_GRACE_MS)),
            background,
            may_return: None,
            reason: if saved {
                record.continuity.reason
            } else {
                Some("notSaved".into())
            },
        })
    }

    /// Records what changed in the live panes since the last pass. Returns how long until a pane
    /// has to be looked at again whatever it does.
    pub async fn sync_pane_records(&self) -> Option<Duration> {
        let mut observations = Vec::new();
        for (session_id, record) in self.pane_records.view() {
            if !matches!(record.state, PaneState::Running | PaneState::Restoring) {
                continue;
            }
            let Some(pty) = self.terminal_service.get_session(&session_id) else {
                continue;
            };
            let agent = if self.session_agent_released(&session_id) {
                AgentSighting::Left
            } else {
                self.session_agent_type(&session_id)
                    .map_or(AgentSighting::Unknown, AgentSighting::Live)
            };
            // An id read only from the launch arguments was not learned from the agent.
            let from_argv = self.session_launch_provider_session(&session_id);
            let provider_session = self
                .session_provider_session(&session_id)
                .filter(|provider| from_argv.as_ref() != Some(provider));
            #[cfg(unix)]
            let group = matches!(agent, AgentSighting::Live(_))
                .then(|| pty.foreground_process_group().ok().flatten())
                .flatten();
            #[cfg(not(unix))]
            let group: Option<u32> = None;
            // ConPTY has no process group, so the listing names the agent. Only until the record
            // holds it.
            #[cfg(windows)]
            let listed = (matches!(agent, AgentSighting::Live(_))
                && !record.processes.get(1).is_some_and(process_alive))
            .then(|| pty.clone());
            let agent_pid = group.filter(|group| Some(*group) != pty.pid());
            // The return-shell wrapper runs its agent in the wrapper's own process group, so the
            // group does not name it. Listed only until the record holds it.
            let wrapped_agent = match &agent {
                AgentSighting::Live(name)
                    if group.is_some()
                        && group == pty.pid()
                        && !record.processes.get(1).is_some_and(process_alive) =>
                {
                    Some(name.clone())
                }
                _ => None,
            };
            #[cfg(not(windows))]
            let listed = ();
            observations.push((
                (pty.pid(), agent_pid, wrapped_agent, listed),
                PaneObservation {
                    agent_process: None,
                    session_id,
                    cwd: None,
                    size: Some(pty.get_size()),
                    agent,
                    provider_session,
                },
            ));
        }
        if observations.is_empty() {
            return None;
        }
        #[cfg(all(feature = "test-support", any(unix, windows)))]
        let listings = Arc::clone(&self.pane_records.listings);
        let with_cwd = ferryx_foundation::task::spawn_blocking(move || {
            // One process listing serves every pane of this pass, taken only when one needs it.
            #[cfg(any(unix, windows))]
            let listing = std::cell::OnceCell::new();
            #[cfg(any(unix, windows))]
            let snapshot = || {
                #[cfg(feature = "test-support")]
                listings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::terminal::foreground::capture_process_snapshot()
                    .inspect_err(|error| {
                        tracing::warn!(%error, "Listing processes for a pane failed");
                    })
                    .ok()
            };
            observations
                .into_iter()
                .map(|((pid, agent_pid, wrapped_agent, listed), mut seen)| {
                    #[cfg(unix)]
                    let agent_pid = agent_pid.or_else(|| {
                        let (leader, agent) = (pid?, wrapped_agent.as_deref()?);
                        use crate::terminal::foreground;
                        // The pane's child is the agent itself: there is nothing to look for.
                        if foreground::process_command(leader)
                            .is_some_and(|command| foreground::runs_agent(&command, agent))
                        {
                            return None;
                        }
                        listing
                            .get_or_init(snapshot)
                            .as_ref()?
                            .agents_in_session(leader, agent)
                            .next()
                    });
                    // Whether the pane's shell was listed with nothing under it, when listed.
                    #[cfg(windows)]
                    let (agent_pid, bare) = match (agent_pid, listed.as_ref()) {
                        (None, Some(session)) => {
                            use crate::terminal::foreground;
                            let observed = listing.get_or_init(snapshot).as_ref().and_then(|all| {
                                foreground::observe_for_quit(session, all).ok().flatten()
                            });
                            // The observer releases only an agent it listed itself, and ConPTY
                            // has no foreground change to make it list a short-lived one.
                            let bare = observed.map(|(_, no_agent)| no_agent);
                            let pid = observed.and_then(|(seen, _)| match seen.foreground {
                                foreground::Foreground::Agent { pid, .. } => Some(pid),
                                _ => None,
                            });
                            (pid, bare)
                        }
                        (agent_pid, _) => (agent_pid, None),
                    };
                    #[cfg(not(windows))]
                    let bare: Option<bool> = {
                        let () = listed;
                        None
                    };
                    #[cfg(not(unix))]
                    drop(wrapped_agent);
                    #[cfg(not(any(unix, windows)))]
                    let agent_pid: Option<u32> = agent_pid;
                    seen.agent_process = agent_pid.map(process_of);
                    seen.cwd = pid
                        .and_then(ferryx_foundation::util::process_cwd)
                        .and_then(|cwd| cwd.to_str().map(str::to_owned));
                    (seen, bare)
                })
                .collect::<Vec<_>>()
        })
        .await;
        let mut again = None;
        match with_cwd {
            // A failed write is logged and retried by the recorder.
            Ok(mut listed) => {
                {
                    let mut shells = self.pane_records.bare_shells.lock();
                    let now = std::time::Instant::now();
                    for (seen, bare) in &mut listed {
                        let Some(bare) = *bare else {
                            continue;
                        };
                        if shells.observe(&seen.session_id, bare, now) {
                            seen.agent = AgentSighting::Left;
                        } else if bare {
                            // A shell back at its prompt prints nothing more.
                            again = Some(QUIT_CONFIRM);
                        }
                    }
                }
                let observations: Vec<_> = listed.into_iter().map(|(seen, _)| seen).collect();
                for seen in &observations {
                    if matches!(seen.agent, AgentSighting::Left)
                        && !self.session_agent_released(&seen.session_id)
                    {
                        self.agent_states.release_foreground(&seen.session_id);
                        self.release_provider_claim(&seen.session_id);
                    }
                }
                drop(self.pane_records.observe(observations).await);
            }
            Err(error) => tracing::warn!(%error, "Reading pane directories failed"),
        }
        again
    }

    /// Runs [`Self::sync_pane_records`] for as long as the service lives: [`SYNC_INTERVAL`] after a
    /// pane prints, reads input, is resized or its agent changes, and once more an interval later,
    /// when the change that followed the activity (a `cd` after its echo) has settled. A daemon
    /// whose panes do nothing makes no pass before [`SYNC_FALLBACK`].
    pub fn spawn_pane_record_sync(self: &Arc<Self>) {
        let service = Arc::downgrade(self);
        let mut activity = self.terminal_service.output_hub().subscribe_activity();
        let mut agents = self.agent_states.subscribe_updates();
        ferryx_foundation::task::spawn(async move {
            let mut due = tokio::time::Instant::now();
            loop {
                let active = tokio::select! {
                    touched = activity.changed() => {
                        if touched.is_err() {
                            return;
                        }
                        true
                    }
                    update = agents.recv() => {
                        if matches!(update, Err(broadcast::error::RecvError::Closed)) {
                            return;
                        }
                        true
                    }
                    () = tokio::time::sleep_until(due) => false,
                };
                if active {
                    tokio::time::sleep(SYNC_INTERVAL).await;
                }
                let Some(service) = service.upgrade() else {
                    return;
                };
                // This pass reads what was announced so far; anything later asks for another.
                activity.mark_unchanged();
                agents = agents.resubscribe();
                #[cfg(feature = "test-support")]
                service
                    .pane_records
                    .passes
                    .send_modify(|passes| passes.0 += 1);
                let again = service.sync_pane_records().await;
                let survival = service.pane_records.forgive_survivors(now_ms()).await;
                // Part of a pass, so that an idle daemon is not woken for it.
                let (store, epoch) = (Arc::clone(&service.pane_continuity), service.epoch);
                match ferryx_foundation::task::spawn_blocking(move || store.note_alive(epoch)).await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "Could not date the pane records"),
                    Err(error) => tracing::warn!(%error, "Dating the pane records failed"),
                }
                #[cfg(feature = "test-support")]
                service
                    .pane_records
                    .passes
                    .send_modify(|passes| passes.1 += 1);
                // A pane the foreground observer has not taken yet does not signal again.
                let settling = active || service.terminal_service.output_hub().activity_pending();
                let wait = [settling.then_some(SYNC_INTERVAL), again, survival]
                    .into_iter()
                    .flatten()
                    .fold(SYNC_FALLBACK, Duration::min)
                    .max(SYNC_INTERVAL);
                due = tokio::time::Instant::now() + wait;
            }
        });
    }

    /// Keeps the pane's record, or files a new one under the registered workspace that holds its
    /// working directory.
    async fn record_keeper_pane(&self, session_id: &str) {
        let Some(pty) = self.terminal_service.get_session(session_id) else {
            return;
        };
        let (pid, size) = (pty.pid(), pty.get_size());
        let existing = self.pane_records.get(session_id);
        let workspaces = self.workspace_service.clone();
        let id = session_id.to_string();
        let built = ferryx_foundation::task::spawn_blocking(move || {
            if let Some(mut record) = existing {
                record.processes = pid.map(process_of).into_iter().collect();
                return Some(record);
            }
            let cwd = pid.and_then(ferryx_foundation::util::process_cwd)?;
            let workspace_id = workspaces
                .catalog()
                .ok()?
                .workspaces
                .iter()
                .filter(|(_, row)| cwd.starts_with(&row.repo_root))
                .max_by_key(|(_, row)| std::path::Path::new(&row.repo_root).as_os_str().len())
                .map(|(workspace_id, _)| workspace_id.clone())?;
            Some(
                SpawnedPane {
                    session_id: &id,
                    workspace_id: &workspace_id,
                    worktree: None,
                    cwd: cwd.to_string_lossy().into_owned(),
                    size,
                    client_request_id: &id,
                    account_id: None,
                    shell: None,
                    startup: None,
                    pid,
                    restore: None,
                }
                .into_record(),
            )
        })
        .await;
        match built {
            Ok(Some(record)) => self.pane_records.adopt(vec![record]).await,
            Ok(None) => {
                tracing::warn!(%session_id, "Adopted session is in no registered workspace")
            }
            Err(error) => tracing::warn!(%error, "Recording an adopted pane failed"),
        }
    }

    /// Records every PTY adopted from a retired keeper (non-handover startup), then watches for
    /// its exit. Each receiver is the one `pump_adopted_output` returned, which closes when the
    /// pane's output ends.
    pub async fn record_adopted_panes(&self, adopted: Vec<(String, watch::Receiver<()>)>) {
        self.record_adopted_panes_inner(adopted, false, &std::collections::HashSet::new())
            .await;
    }

    /// Records every PTY adopted in a handover (plus any sessions adopted from a retired keeper
    /// during the same startup), then watches for its exit.
    ///
    /// During a handover, a session without metadata or an existing pane record is an ownerless
    /// shell unless it was adopted from the retired keeper; skip `record_keeper_pane` so it is not
    /// filed under whichever project holds its current directory.
    pub async fn record_adopted_panes_for_handover(
        &self,
        adopted: Vec<(String, watch::Receiver<()>)>,
        keeper_adopted: &std::collections::HashSet<String>,
    ) {
        self.record_adopted_panes_inner(adopted, true, keeper_adopted)
            .await;
    }

    async fn record_adopted_panes_inner(
        &self,
        adopted: Vec<(String, watch::Receiver<()>)>,
        handover: bool,
        keeper_adopted: &std::collections::HashSet<String>,
    ) {
        let mut panes = Vec::new();
        for (session_id, _) in &adopted {
            let meta = self.session_metadata.read().get(session_id).cloned();
            let Some(meta) = meta else {
                // A keeper pane: no earlier spawn of this daemon described it.
                // In a handover, only call `record_keeper_pane` for sessions that came from the
                // retired keeper or already have a pane record; an ownerless shell keeps only its
                // exit watch.
                if !handover
                    || keeper_adopted.contains(session_id)
                    || self.pane_records.get(session_id).is_some()
                {
                    self.record_keeper_pane(session_id).await;
                }
                continue;
            };
            if crate::ssh::projects::is_remote(&meta.workspace_id) {
                continue;
            }
            let pty = self.terminal_service.get_session(session_id);
            let resume = meta
                .provider_claim
                .as_ref()
                .map(|claim| claim.resume_startup());
            panes.push((
                pty.as_ref().and_then(|pty| pty.pid()),
                session_id.clone(),
                meta.workspace_id,
                meta.worktree,
                meta.cwd.to_string_lossy().into_owned(),
                pty.map_or((80, 24), |pty| pty.get_size()),
                meta.client_request_id,
                resume,
            ));
        }
        let built = ferryx_foundation::task::spawn_blocking(move || {
            panes
                .into_iter()
                .map(
                    |(pid, session_id, workspace_id, worktree, cwd, size, request, resume)| {
                        SpawnedPane {
                            session_id: &session_id,
                            workspace_id: &workspace_id,
                            worktree,
                            cwd,
                            size,
                            client_request_id: &request,
                            account_id: None,
                            shell: None,
                            startup: resume.as_ref(),
                            pid,
                            restore: None,
                        }
                        .into_record()
                    },
                )
                .collect::<Vec<_>>()
        })
        .await;
        match built {
            Ok(records) => self.pane_records.adopt(records).await,
            Err(error) => tracing::warn!(%error, "Recording adopted panes failed"),
        }
        for (session_id, mut ended) in adopted {
            let pty = self.terminal_service.get_session(&session_id);
            let exit_slot = self.terminal_service.output_hub().exit_status(&session_id);
            let records = Arc::clone(&self.pane_records);
            ferryx_foundation::task::spawn(async move {
                // The sender is only ever dropped.
                let _ = ended.changed().await;
                let relinquished = pty.as_ref().is_some_and(|pty| pty.is_relinquished());
                let code = exit_slot
                    .and_then(|slot| {
                        let code = *slot.read();
                        code
                    })
                    .or_else(|| {
                        pty.and_then(|pty| match pty.state() {
                            crate::terminal::PtySessionState::Exited { code } => code,
                            _ => None,
                        })
                    });
                records.process_ended(&session_id, code, relinquished).await;
            });
        }
    }
}
