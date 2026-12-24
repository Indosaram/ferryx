//! Sync of the memory the agent harnesses on this machine keep (mhc first) within one bot group.
//!
//! - [`AgentMemoryPort`] is all this module knows of a harness: which memory identities it has, what
//!   changed in one since a cursor, how to apply a peer's rows, and whether it can sync at all.
//! - [`AgentSync::round`] moves rows between the ports and the group's memory store
//!   (`ferryx_hub::sync::append_export` and `pending_rows`). It exports before it applies, so a local
//!   change made without a peer's version is stored beside it and never on top of it.
//! - The store's rows travel in the rounds of `memory_sync`'s exchange driver; a round here that
//!   stored rows wakes that driver, and rows that arrive ([`super::memory_sync`]'s ledger on a member,
//!   its backend on the holder) wake this one at once.
//! - What a harness holds is what it says after an apply, not what it was given: a version it kept
//!   beside its own stays a conflict of the group until someone resolves it.
//! - A round runs at the start, [`DEBOUNCE`] after a harness committed memory, when rows arrived and
//!   on `memory_sync::TICK`. An identity whose version marker did not move is not exported again; rows
//!   the harness refused are offered to it again in every round.
//! - A harness that is missing, too old or failing is disabled alone, with the reason in
//!   `hub.memorySync`; the peers then stop being told that it is supported here.
//! - One group at a time: the driver belongs to one bot, and a bot switch waits for its running
//!   step before another group's driver starts. What the machine shared in other groups stays out
//!   of this one (`ForeignMemory`).
//!
//! Messages here never carry memory content.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::harness::HarnessKind;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::sync::{self, AgentExport, AgentMemoryRow, ForeignMemory, MemoryStore, RowOutcome};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::memory_sync::{wait_stop, SyncStatus, TICK};

/// Commits that follow each other this closely are exported once.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(5);
/// Most content handed to a harness in one call.
const APPLY_BATCH_BYTES: usize = 8 * 1024 * 1024;
/// Most rows handed to a harness in one call: a call has a time limit, and small files add up.
const APPLY_BATCH_ROWS: usize = 200;
/// The code of a [`PortError`] for a call that took too long: the next batch is half as large.
pub(crate) const TIMED_OUT: &str = "TIMED_OUT";

/// Why a harness could not do something. The message must not carry memory content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortError {
    pub code: &'static str,
    pub message: String,
}

impl PortError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// One memory of a harness that syncs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PortIdentity {
    /// The same on every machine for the same project; never a path.
    pub key: String,
    /// Changes whenever the memory may have changed; `None` exports it every round.
    pub version: Option<String>,
    /// Directories whose direct entries change when the harness commits this memory.
    pub watch: Vec<PathBuf>,
}

/// What a harness can sync now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PortIdentities {
    pub identities: Vec<PortIdentity>,
    /// Memories it has and cannot sync, with the reason.
    pub unreadable: BTreeMap<String, String>,
}

/// One export of an identity.
#[derive(Debug, Clone, Default)]
pub(crate) struct PortExport {
    pub export: AgentExport,
    /// Memories the harness has now and does not share: secret, too large or unreadable.
    pub left_out: usize,
}

/// A harness whose memory syncs. Calls run off the async runtime threads.
#[async_trait]
pub(crate) trait AgentMemoryPort: Send + Sync {
    /// The id its rows carry between machines.
    fn harness(&self) -> &'static str;
    /// Whether the harness is here and can sync; the error is shown to the owner.
    async fn status(&self) -> Result<(), PortError>;
    /// The identities `group` may share. A harness that has memory but cannot list it is an error,
    /// never an empty list.
    async fn identities(&self, group: &SupervisorId) -> Result<PortIdentities, PortError>;
    /// What changed in `identity` since `cursor`; everything when the cursor is `None` or unknown.
    /// Rows this machine applied unchanged are not changes. A deleted memory is a tombstone. A row's
    /// `supersedes` names versions that were kept beside the memory and that the owner has since
    /// resolved in it.
    async fn export(&self, identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError>;
    /// Applies `rows` (at most one of each memory) and answers for each, in order, which content the
    /// harness holds for that memory now and whether that contains the row. A row whose
    /// `parent_sha256` is not its content must not replace it: the harness merges the two, or keeps
    /// the row beside its own and says so with `contains: false`. It may see a row it already
    /// applied, or once left out: when its content is the row's `parent_sha256` now, the row replaces
    /// it all the same. A difference in line endings only is no edit of the owner. A row's `supersedes` are out of date with it: what the harness kept beside
    /// for them goes, unless the owner wrote in it. A call that takes too long fails with [`TIMED_OUT`] and must leave nothing
    /// half applied for the next call.
    async fn apply(
        &self,
        identity: &str,
        rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError>;
}

/// One harness in `hub.memorySync.status.harnesses`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HarnessStatus {
    pub harness: String,
    /// Whether this machine tells its peers that it syncs the harness.
    pub enabled: bool,
    /// Neither enabled nor an error: it was not looked at yet.
    pub error: Option<String>,
    /// The identities it has on this machine. Rows of others wait in the store.
    pub identities: BTreeSet<String>,
    /// Identities whose last export or apply failed, or that the harness cannot read.
    pub identity_errors: BTreeMap<String, String>,
    /// Memories per identity that were not shared: secret, malformed or too large.
    pub left_out: BTreeMap<String, usize>,
}

/// The harnesses `status` says are enabled.
pub(crate) fn supported(status: &SyncStatus) -> Vec<String> {
    status
        .harnesses
        .iter()
        .filter(|harness| harness.enabled)
        .map(|harness| harness.harness.clone())
        .collect()
}

/// Watches directories for changes of their direct entries.
#[async_trait]
pub(crate) trait DirWatch: Send + Sync {
    /// Watches exactly `dirs` from now on.
    async fn set(&self, dirs: BTreeSet<PathBuf>);
}

/// What the agent memory driver shares with the exchange driver of the same bot.
pub(crate) struct Shared {
    pub store: MemoryStore,
    /// Where the memory stores of this machine's groups are.
    pub data_dir: PathBuf,
    /// Wakes the exchange driver.
    pub outgoing: Arc<Notify>,
    /// Woken when a peer's rows were stored.
    pub incoming: Arc<Notify>,
    pub status: Arc<Mutex<SyncStatus>>,
}

/// The last export of one identity.
#[derive(Clone, Default)]
struct Exported {
    version: Option<String>,
    /// What the harness left out of it.
    left_out: usize,
    /// Rows of any export so far that the store did not take.
    dropped: usize,
}

/// The sync of one group's agent memory on this machine.
pub(crate) struct AgentSync {
    bot: SupervisorId,
    shared: Shared,
    ports: Vec<Arc<dyn AgentMemoryPort>>,
    foreign: tokio::sync::OnceCell<ForeignMemory>,
    /// By (harness, identity).
    exported: Mutex<BTreeMap<(&'static str, String), Exported>>,
    /// How often the batch of an identity was halved, by (harness, identity).
    halved: Mutex<BTreeMap<(&'static str, String), u32>>,
    /// Harnesses whose permanent refusals were offered again since the driver started.
    retried: Mutex<BTreeSet<&'static str>>,
    dirs: Arc<dyn DirWatch>,
    stop: watch::Receiver<bool>,
}

fn stored(error: ferryx_hub::HubError) -> PortError {
    tracing::debug!(%error, "agent memory store");
    PortError::new(
        "STORAGE",
        "the agent memory store could not be read or written",
    )
}

impl AgentSync {
    pub(crate) fn new(
        bot: SupervisorId,
        shared: Shared,
        ports: Vec<Arc<dyn AgentMemoryPort>>,
        dirs: Arc<dyn DirWatch>,
        stop: watch::Receiver<bool>,
    ) -> Self {
        // Named from the start, so that nobody takes them for harnesses this machine does not sync.
        {
            let mut status = shared.status.lock().unwrap_or_else(|e| e.into_inner());
            for port in &ports {
                if !status.harnesses.iter().any(|h| h.harness == port.harness()) {
                    status.harnesses.push(HarnessStatus {
                        harness: port.harness().to_owned(),
                        ..HarnessStatus::default()
                    });
                }
            }
        }
        Self {
            bot,
            shared,
            ports,
            foreign: tokio::sync::OnceCell::new(),
            exported: Mutex::default(),
            halved: Mutex::default(),
            retried: Mutex::default(),
            dirs,
            stop,
        }
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// What the machine's other groups own here. Only one group is active at a time, so it does
    /// not change while this driver runs.
    async fn foreign(&self) -> Result<&ForeignMemory, PortError> {
        self.foreign
            .get_or_try_init(|| async {
                let (data_dir, bot) = (self.shared.data_dir.clone(), self.bot.clone());
                let others = ferryx_foundation::blocking::run_blocking(move || {
                    super::memory_sync::other_store_paths(&data_dir, &bot)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                })
                .await
                .map_err(|error| {
                    PortError::new(
                        "STORAGE",
                        format!(
                            "this machine's other memory stores are unknown: {}",
                            error.message
                        ),
                    )
                })?;
                let mut foreign = ForeignMemory::default();
                for path in &others {
                    let other = MemoryStore::open(path).await.map_err(stored)?;
                    foreign.add(&other, &self.bot).await.map_err(stored)?;
                }
                Ok(foreign)
            })
            .await
    }

    /// Records `next`; returns whether it enabled the harness.
    fn report(&self, next: HarnessStatus) -> bool {
        let mut status = self.shared.status.lock().unwrap_or_else(|e| e.into_inner());
        let known = status
            .harnesses
            .iter_mut()
            .find(|known| known.harness == next.harness);
        let was = known.as_deref().cloned();
        if was.as_ref().and_then(|was| was.error.as_ref()) != next.error.as_ref() {
            if let Some(error) = &next.error {
                tracing::warn!(harness = %next.harness, %error, "agent memory of this harness does not sync");
            }
        }
        let enabled = next.enabled && !was.is_some_and(|was| was.enabled);
        match known {
            Some(known) => *known = next,
            None => status.harnesses.push(next),
        }
        enabled
    }

    fn enabled(&self, harness: &str) -> bool {
        supported(&self.shared.status.lock().unwrap_or_else(|e| e.into_inner()))
            .iter()
            .any(|enabled| enabled == harness)
    }

    /// One pass over every harness. A failing one does not hold the others up.
    pub(crate) async fn round(&self) {
        let foreign = self.foreign().await;
        let mut dirs = BTreeSet::new();
        let mut moved = false;
        for port in &self.ports {
            if self.stopped() {
                return;
            }
            let mut next = HarnessStatus {
                harness: port.harness().to_owned(),
                ..HarnessStatus::default()
            };
            let result = match &foreign {
                Ok(foreign) => {
                    self.port_round(port.as_ref(), foreign, &mut dirs, &mut next)
                        .await
                }
                Err(error) => Err(error.clone()),
            };
            match result {
                Ok(stored) => {
                    next.enabled = true;
                    moved |= stored;
                }
                Err(error) => next.error = Some(error.to_string()),
            }
            moved |= self.report(next);
        }
        self.dirs.set(dirs).await;
        if moved {
            self.shared.outgoing.notify_one();
        }
    }

    /// Syncs one harness with the store. Returns whether the store has new rows of it. An error
    /// is the harness's; a failing identity is reported in `next` and the others go on.
    async fn port_round(
        &self,
        port: &dyn AgentMemoryPort,
        foreign: &ForeignMemory,
        dirs: &mut BTreeSet<PathBuf>,
        next: &mut HarnessStatus,
    ) -> Result<bool, PortError> {
        if !self.enabled(port.harness()) {
            port.status().await?;
        }
        let listed = port.identities(&self.bot).await?;
        next.identity_errors = listed.unreadable;
        next.identities = listed.identities.iter().map(|i| i.key.clone()).collect();
        let first = self
            .retried
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(port.harness());
        sync::retry_refused(&self.shared.store, &self.bot, port.harness(), first)
            .await
            .map_err(stored)?;
        let mut moved = false;
        for identity in listed.identities {
            if self.stopped() {
                break;
            }
            dirs.extend(identity.watch.iter().cloned());
            match self.identity_round(port, foreign, &identity).await {
                Ok(stored) => moved |= stored,
                Err(error) => {
                    tracing::debug!(harness = port.harness(), identity = %identity.key, %error, "agent memory identity not synced");
                    next.identity_errors
                        .insert(identity.key.clone(), error.to_string());
                }
            }
            let last = self.last_export(port.harness(), &identity.key);
            if last.left_out + last.dropped > 0 {
                next.left_out
                    .insert(identity.key, last.left_out + last.dropped);
            }
        }
        Ok(moved)
    }

    fn last_export(&self, harness: &'static str, identity: &str) -> Exported {
        self.exported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(harness, identity.to_owned()))
            .cloned()
            .unwrap_or_default()
    }

    async fn identity_round(
        &self,
        port: &dyn AgentMemoryPort,
        foreign: &ForeignMemory,
        identity: &PortIdentity,
    ) -> Result<bool, PortError> {
        let harness = port.harness();
        let last = self.last_export(harness, &identity.key);
        let mut moved = false;
        if identity.version.is_none() || identity.version != last.version {
            let cursor = sync::export_cursor(&self.shared.store, &self.bot, harness, &identity.key)
                .await
                .map_err(stored)?;
            let answer = port.export(&identity.key, cursor.as_deref()).await?;
            let report = sync::append_export(
                &self.shared.store,
                &self.bot,
                harness,
                &identity.key,
                &answer.export,
                foreign,
            )
            .await
            .map_err(stored)?;
            if report.refused > 0 {
                tracing::warn!(harness, identity = %identity.key, refused = report.refused, "agent memory rows were not stored: secret, malformed or too large");
            }
            moved = report.stored > 0;
            self.exported
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    (harness, identity.key.clone()),
                    Exported {
                        version: identity.version.clone(),
                        left_out: answer.left_out,
                        dropped: last.dropped + report.refused,
                    },
                );
        }
        let batch = (harness, identity.key.clone());
        let halved = self
            .halved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&batch)
            .copied()
            .unwrap_or_default();
        while !self.stopped() {
            let rows = sync::pending_rows(
                &self.shared.store,
                &self.bot,
                harness,
                &identity.key,
                foreign,
                APPLY_BATCH_ROWS >> halved,
                APPLY_BATCH_BYTES >> halved,
            )
            .await
            .map_err(stored)?;
            if rows.is_empty() {
                break;
            }
            let outcomes = port
                .apply(&identity.key, &rows)
                .await
                .inspect_err(|error| {
                    // One row is a batch that cannot shrink.
                    if error.code == TIMED_OUT && rows.len() > 1 {
                        self.halved
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(batch.clone(), halved + 1);
                    }
                })?;
            if outcomes.len() != rows.len() {
                return Err(PortError::new(
                    "INVALID_ANSWER",
                    "the harness did not answer for every row",
                ));
            }
            let outcomes: Vec<_> = rows.into_iter().zip(outcomes).collect();
            sync::record_outcomes(&self.shared.store, &self.bot, harness, &outcomes)
                .await
                .map_err(stored)?;
        }
        Ok(moved)
    }
}

#[async_trait]
pub(crate) trait Rounds: Send + Sync {
    async fn round(&self);
}

#[async_trait]
impl Rounds for AgentSync {
    async fn round(&self) {
        AgentSync::round(self).await;
    }
}

/// Runs `rounds` until `stop`: at once, [`DEBOUNCE`] after `changed`, at once on `incoming` and every
/// [`TICK`]. A running round is never dropped, so a call to a harness does not outlive its driver.
pub(crate) async fn run(
    rounds: &dyn Rounds,
    changed: Arc<Notify>,
    incoming: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    let mut due = Instant::now();
    loop {
        tokio::select! {
            biased;
            () = wait_stop(&mut stop) => return,
            () = tokio::time::sleep_until(due) => {
                due = Instant::now() + TICK;
                rounds.round().await;
            }
            () = incoming.notified() => due = Instant::now(),
            () = changed.notified() => due = due.min(Instant::now() + DEBOUNCE),
        }
    }
}

/// [`DirWatch`] over the platform's file events. What cannot be watched is left to the tick.
pub(crate) struct NotifyWatch {
    changed: Arc<Notify>,
    state: Arc<Mutex<Option<Watched>>>,
}

struct Watched {
    watcher: notify::RecommendedWatcher,
    dirs: BTreeSet<PathBuf>,
}

/// Whether `event` may be a commit: not a read, and not only git's lock files.
fn is_commit(event: &notify::Event) -> bool {
    !matches!(event.kind, notify::EventKind::Access(_))
        && (event.paths.is_empty()
            || event
                .paths
                .iter()
                .any(|path| path.extension().is_none_or(|ext| ext != "lock")))
}

impl NotifyWatch {
    pub(crate) fn new(changed: Arc<Notify>) -> Self {
        Self {
            changed,
            state: Arc::default(),
        }
    }
}

#[async_trait]
impl DirWatch for NotifyWatch {
    async fn set(&self, dirs: BTreeSet<PathBuf>) {
        let state = Arc::clone(&self.state);
        let changed = Arc::clone(&self.changed);
        let set = ferryx_foundation::blocking::run_blocking(move || {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = rewatch(&mut state, dirs, changed) {
                tracing::debug!(%error, "agent memory commits are not watched; the tick covers them");
            }
            Ok(())
        })
        .await;
        if let Err(error) = set {
            tracing::debug!(error = %error.message, "agent memory watch not updated");
        }
    }
}

fn rewatch(
    state: &mut Option<Watched>,
    dirs: BTreeSet<PathBuf>,
    changed: Arc<Notify>,
) -> notify::Result<()> {
    use notify::Watcher as _;
    if state.is_none() {
        if dirs.is_empty() {
            return Ok(());
        }
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if event.as_ref().is_ok_and(is_commit) {
                changed.notify_one();
            }
        })?;
        *state = Some(Watched {
            watcher,
            dirs: BTreeSet::new(),
        });
    }
    let Some(watched) = state else {
        return Ok(());
    };
    for gone in watched.dirs.difference(&dirs) {
        // A directory that was removed has no watch left to end.
        if let Err(error) = watched.watcher.unwatch(gone) {
            tracing::debug!(%error, "agent memory directory was not watched any more");
        }
    }
    let mut now = BTreeSet::new();
    let mut failed = None;
    for dir in dirs {
        let result = if watched.dirs.contains(&dir) {
            Ok(())
        } else {
            watched
                .watcher
                .watch(&dir, notify::RecursiveMode::NonRecursive)
        };
        match result {
            Ok(()) => {
                now.insert(dir);
            }
            Err(error) => failed = Some(error),
        }
    }
    watched.dirs = now;
    failed.map_or(Ok(()), Err)
}

/// A harness Ferryx runs and has no adapter for. Its status says so; no folder of it is guessed.
struct Unsupported(HarnessKind);

impl Unsupported {
    fn error(&self) -> PortError {
        PortError::new(
            "UNSUPPORTED",
            format!("{} memory cannot be synced", self.0.as_str()),
        )
    }
}

#[async_trait]
impl AgentMemoryPort for Unsupported {
    fn harness(&self) -> &'static str {
        self.0.as_str()
    }

    async fn status(&self) -> Result<(), PortError> {
        Err(self.error())
    }

    async fn identities(&self, _group: &SupervisorId) -> Result<PortIdentities, PortError> {
        Err(self.error())
    }

    async fn export(
        &self,
        _identity: &str,
        _cursor: Option<&str>,
    ) -> Result<PortExport, PortError> {
        Err(self.error())
    }

    async fn apply(
        &self,
        _identity: &str,
        _rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError> {
        Err(self.error())
    }
}

/// Every harness Ferryx registers. The adapters keep what they synced in `data_dir`.
fn ports(home: &Path, data_dir: &Path, machine: &str) -> Vec<Arc<dyn AgentMemoryPort>> {
    let states = data_dir.join("agent-memory");
    vec![
        Arc::new(super::agent_memory_mhc::MhcPort::new(home)),
        Arc::new(super::agent_memory_claude::ClaudePort::new(
            home, &states, machine,
        )),
        Arc::new(super::agent_memory_codex::CodexPort::new(
            home, &states, machine,
        )),
        Arc::new(Unsupported(HarnessKind::OpenCode)),
        Arc::new(Unsupported(HarnessKind::Cursor)),
        Arc::new(Unsupported(HarnessKind::Acp)),
        Arc::new(Unsupported(HarnessKind::Custom)),
    ]
}

/// The agent memory driver of `bot`, until `stop`.
pub(super) async fn run_for(bot: SupervisorId, shared: Shared, stop: watch::Receiver<bool>) {
    let Some(home) = ferryx_hub::hub_env::home_dir() else {
        tracing::warn!("agent memory does not sync: this machine has no home directory");
        return;
    };
    let changed = Arc::new(Notify::new());
    let incoming = Arc::clone(&shared.incoming);
    let dirs = Arc::new(NotifyWatch::new(Arc::clone(&changed)));
    let machine = super::checkpoint::lease_machine_id().await;
    let ports = ports(&home, &shared.data_dir, &machine);
    let sync = AgentSync::new(bot, shared, ports, dirs, stop.clone());
    run(&sync, changed, incoming, stop).await;
}

#[cfg(test)]
#[path = "agent_memory_tests.rs"]
mod tests;
