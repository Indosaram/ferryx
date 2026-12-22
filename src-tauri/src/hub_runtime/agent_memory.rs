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
//! - A round runs at the start, [`DEBOUNCE`] after a harness committed memory, when rows arrived and
//!   on `memory_sync::TICK`. An identity whose version marker did not move is not exported again.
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
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::sync::{self, AgentExport, AgentMemoryRow, ForeignMemory, MemoryStore, RowOutcome};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::memory_sync::{wait_stop, SyncStatus, TICK};

/// Commits that follow each other this closely are exported once.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(5);
/// Most content handed to a harness in one call.
const APPLY_BATCH_BYTES: usize = 8 * 1024 * 1024;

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

/// A harness whose memory syncs. Calls run off the async runtime threads.
#[async_trait]
pub(crate) trait AgentMemoryPort: Send + Sync {
    /// The id its rows carry between machines.
    fn harness(&self) -> &'static str;
    /// Whether the harness is here and can sync; the error is shown to the owner.
    async fn status(&self) -> Result<(), PortError>;
    /// The identities `group` may share. A harness that has memory but cannot list it is an error,
    /// never an empty list.
    async fn identities(&self, group: &SupervisorId) -> Result<Vec<PortIdentity>, PortError>;
    /// What changed in `identity` since `cursor`; everything when the cursor is `None` or unknown.
    /// Rows this machine applied unchanged are not changes. A deleted memory is a tombstone.
    async fn export(&self, identity: &str, cursor: Option<&str>) -> Result<AgentExport, PortError>;
    /// Applies `rows` (at most one of each memory) and answers one outcome for each, in order. It
    /// may see a row it already applied, and it keeps both versions when a row's
    /// `parent_sha256` is not its content.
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
    pub error: Option<String>,
    /// Identities whose last export or apply failed.
    pub identity_errors: BTreeMap<String, String>,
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

/// The sync of one group's agent memory on this machine.
pub(crate) struct AgentSync {
    bot: SupervisorId,
    store: MemoryStore,
    ports: Vec<Arc<dyn AgentMemoryPort>>,
    /// Where the memory stores of this machine's groups are.
    data_dir: PathBuf,
    foreign: tokio::sync::OnceCell<ForeignMemory>,
    /// The version marker of each (harness, identity) last exported.
    exported: Mutex<BTreeMap<(&'static str, String), String>>,
    dirs: Arc<dyn DirWatch>,
    /// Wakes the exchange driver.
    outgoing: Arc<Notify>,
    status: Arc<Mutex<SyncStatus>>,
    stop: watch::Receiver<bool>,
}

fn stored(error: ferryx_hub::HubError) -> PortError {
    tracing::debug!(%error, "agent memory store");
    PortError::new("STORAGE", "the agent memory store could not be read or written")
}

impl AgentSync {
    pub(crate) fn new(
        bot: SupervisorId,
        store: MemoryStore,
        ports: Vec<Arc<dyn AgentMemoryPort>>,
        data_dir: PathBuf,
        dirs: Arc<dyn DirWatch>,
        outgoing: Arc<Notify>,
        status: Arc<Mutex<SyncStatus>>,
        stop: watch::Receiver<bool>,
    ) -> Self {
        Self {
            bot,
            store,
            ports,
            data_dir,
            foreign: tokio::sync::OnceCell::new(),
            exported: Mutex::default(),
            dirs,
            outgoing,
            status,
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
                let (data_dir, bot) = (self.data_dir.clone(), self.bot.clone());
                let others = crate::ipc::run_blocking(move || {
                    super::memory_sync::other_store_paths(&data_dir, &bot)
                        .map_err(crate::ipc::IpcError::internal)
                })
                .await
                .map_err(|error| {
                    PortError::new(
                        "STORAGE",
                        format!("this machine's other memory stores are unknown: {}", error.message),
                    )
                })?;
                let mut foreign = ForeignMemory::default();
                for path in &others {
                    let other = MemoryStore::open(path).await.map_err(stored)?;
                    foreign.add(&other, &self.bot).await.map_err(stored)?;
                }
                for port in &self.ports {
                    sync::retry_refused(&self.store, &self.bot, port.harness())
                        .await
                        .map_err(stored)?;
                }
                Ok(foreign)
            })
            .await
    }

    /// Records `next`; returns whether it enabled the harness.
    fn report(&self, next: HarnessStatus) -> bool {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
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
        supported(&self.status.lock().unwrap_or_else(|e| e.into_inner()))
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
            self.outgoing.notify_one();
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
        let mut moved = false;
        for identity in port.identities(&self.bot).await? {
            if self.stopped() {
                break;
            }
            dirs.extend(identity.watch.iter().cloned());
            match self.identity_round(port, foreign, &identity).await {
                Ok(stored) => moved |= stored,
                Err(error) => {
                    tracing::debug!(harness = port.harness(), identity = %identity.key, %error, "agent memory identity not synced");
                    next.identity_errors
                        .insert(identity.key, error.to_string());
                }
            }
        }
        Ok(moved)
    }

    async fn identity_round(
        &self,
        port: &dyn AgentMemoryPort,
        foreign: &ForeignMemory,
        identity: &PortIdentity,
    ) -> Result<bool, PortError> {
        let harness = port.harness();
        let slot = (harness, identity.key.clone());
        let seen = self
            .exported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&slot)
            .cloned();
        let mut moved = false;
        if identity.version.is_none() || identity.version != seen {
            let cursor = sync::export_cursor(&self.store, &self.bot, harness, &identity.key)
                .await
                .map_err(stored)?;
            let export = port.export(&identity.key, cursor.as_deref()).await?;
            let report = sync::append_export(
                &self.store,
                &self.bot,
                harness,
                &identity.key,
                &export,
                foreign,
            )
            .await
            .map_err(stored)?;
            if report.refused > 0 {
                tracing::warn!(harness, identity = %identity.key, refused = report.refused, "agent memory rows were not stored: secret, malformed or too large");
            }
            moved = report.stored > 0;
            if let Some(version) = &identity.version {
                self.exported
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(slot, version.clone());
            }
        }
        while !self.stopped() {
            let rows = sync::pending_rows(
                &self.store,
                &self.bot,
                harness,
                &identity.key,
                foreign,
                APPLY_BATCH_BYTES,
            )
            .await
            .map_err(stored)?;
            if rows.is_empty() {
                break;
            }
            let outcomes = port.apply(&identity.key, &rows).await?;
            if outcomes.len() != rows.len() {
                return Err(PortError::new(
                    "INVALID_ANSWER",
                    "the harness did not answer for every row",
                ));
            }
            let outcomes: Vec<_> = rows.into_iter().zip(outcomes).collect();
            sync::record_outcomes(&self.store, &self.bot, harness, &outcomes)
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
        let set = crate::ipc::run_blocking(move || {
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

/// The harnesses this build syncs.
fn ports(home: &Path) -> Vec<Arc<dyn AgentMemoryPort>> {
    vec![Arc::new(super::agent_memory_mhc::MhcPort::new(home))]
}

/// What [`run_for`] shares with the exchange driver of the same bot.
pub(super) struct Shared {
    pub store: MemoryStore,
    pub data_dir: PathBuf,
    pub outgoing: Arc<Notify>,
    pub incoming: Arc<Notify>,
    pub status: Arc<Mutex<SyncStatus>>,
}

/// The agent memory driver of `bot`, until `stop`.
pub(super) async fn run_for(bot: SupervisorId, shared: Shared, stop: watch::Receiver<bool>) {
    let Some(home) = ferryx_hub::hub_env::home_dir() else {
        tracing::warn!("agent memory does not sync: this machine has no home directory");
        return;
    };
    let changed = Arc::new(Notify::new());
    let sync = AgentSync::new(
        bot,
        shared.store,
        ports(&home),
        shared.data_dir,
        Arc::new(NotifyWatch::new(Arc::clone(&changed))),
        shared.outgoing,
        shared.status,
        stop.clone(),
    );
    run(&sync, changed, shared.incoming, stop).await;
}

#[cfg(test)]
#[path = "agent_memory_tests.rs"]
mod tests;
