//! Synced supervisor memory on every machine (plan `goat-supervisor-lease-chat-ui` rev 4, lane 7).
//!
//! - The store ([`open_daemon_store`]): `<data dir>/supervisor-memory.sqlite`, next to the chat
//!   outbox, owner-only, opened at daemon start on every lease role and kept for
//!   [`current_store`]. It lives outside the hub directory on purpose: a checkpoint export reads
//!   only `hub.sqlite` (through its pool), the env file, the profile and the legacy memory repo,
//!   and an import or staged swap only writes `hub.sqlite*`, the staging directories, the env
//!   file, the profile and that repo, so neither ever reads or moves this file.
//! - [`on_generation_open`]: a new hub generation moves any memory rows left in `hub.sqlite`
//!   into the store (`ferryx_hub::sync::import_from_hub`) and serves its memory from the store.
//!   When the store cannot open, the generation gets `MemoryStore::unavailable` (every memory
//!   call fails) and [`status`] carries the open failure; memory is never served from
//!   `hub.sqlite`.
//! - [`StoreMemoryBackend`]: the [`MemoryBackend`] over the store, used by `chat_dispatch`, the
//!   device routes and the `supervisor/peer/memory-sync` route on every role.
//! - [`spawn_driver`]: a standby exchanges rounds with the holder (star topology); the holder
//!   never initiates. A round runs after a local write (debounced [`DEBOUNCE`]), when the link
//!   to the holder comes up, when the holder changes and on a [`TICK`]; a failed round backs off
//!   from [`BACKOFF_FIRST`] doubling to [`BACKOFF_MAX`]. A holder without
//!   `supervisorMemorySyncV1` is skipped until the holder changes, reported once in the log and
//!   kept in [`SyncStatus`]. A round that applied rows here emits `ChatEvent::MemoryChanged`.
//! - [`snapshot`]: the supervisor snapshot's `hub.memorySync` (`{status, peers}`).
//!
//! Every memory write here is stamped with this machine's lease machine id
//! ([`writer_machine_id`]) through `ops::run_memory_op`, the function the hub's `run_op` uses.
//!
//! A round is `ferryx_hub::sync::prepare_exchange`, one `HolderCall::MemorySync`, then
//! `complete_exchange` (or `record_exchange_failure`): the cursors live in the store's
//! `memory_sync_peers`, and rows pulled from the holder are never pushed back to it.
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{self, hub_failure, ChatEvent, ChatOp};
use ferryx_hub::sync::{
    self, ExchangeOutcome, MemoryExchangeRequest, MemoryExchangeResponse, MemoryStore,
    PreparedExchange,
};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::chat_seams::{HolderChannel, LinkHolderChannel, MemoryBackend};
use super::holder_forward::HolderCall;
use crate::remote::state::RemoteGatewayState;

/// The one memory-op function the hub's `run_op` uses too; callers here pass the writer id.
pub(crate) use ferryx_hub::supervisor_chat::ops::run_memory_op;

/// The store's file name in the Ferryx data directory.
pub(crate) const STORE_FILE: &str = "supervisor-memory.sqlite";
/// A local write is exchanged this long after it, together with any write that follows it.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(1);
/// How often the driver looks at the holder and the link to it.
pub(crate) const WATCH: Duration = Duration::from_secs(1);
/// A round runs at least this often while a holder is followed.
pub(crate) const TICK: Duration = Duration::from_secs(60);
pub(crate) const BACKOFF_FIRST: Duration = Duration::from_secs(1);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Pages one round exchanges at most; the next trigger continues.
const MAX_PAGES_PER_ROUND: usize = 64;

#[cfg(not(test))]
static STORE: super::Slot<MemoryStore> = std::sync::RwLock::new(None);
#[cfg(test)]
thread_local! {
    static STORE: std::cell::RefCell<Option<MemoryStore>> = const { std::cell::RefCell::new(None) };
}

/// Serializes opening: the daemon start and a generation open may both ask for the store.
static OPENING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
/// Woken by every local memory write ([`StoreMemoryBackend`]).
static LOCAL_WRITE: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));
static STATUS: LazyLock<Arc<Mutex<SyncStatus>>> = LazyLock::new(Arc::default);

/// Opens this machine's memory store (any role) and keeps it for [`current_store`]; a store
/// already open is returned as it is. The outcome is kept in [`status`] (`storeError`).
pub(crate) async fn open_daemon_store() -> Result<MemoryStore, RequestFailure> {
    let _opening = OPENING.lock().await;
    if let Some(store) = current_store() {
        return Ok(store);
    }
    let opened = match store_path() {
        Some(path) => open_store_at(&path).await,
        None => Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the Ferryx data directory cannot be resolved for the supervisor memory store",
        )),
    };
    set_store_error(opened.as_ref().err());
    let store = opened?;
    super::slot_set(&STORE, Some(store.clone()));
    Ok(store)
}

fn set_store_error(failure: Option<&RequestFailure>) {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).store_error =
        failure.map(|failure| StoreError {
            code: failure.code.to_string(),
            message: failure.message.to_string(),
        });
}

/// The store [`open_daemon_store`] opened, if it did.
pub(crate) fn current_store() -> Option<MemoryStore> {
    super::slot_get(&STORE)
}

/// `<data dir>/supervisor-memory.sqlite`. Unit tests never open the machine's real store: a test
/// that boots a hub generation gets `MemoryStore::unavailable`, and store tests use
/// [`open_store_at`].
fn store_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join(STORE_FILE))
}

/// Opens (creating owner-only) the store file at `path`.
pub(crate) async fn open_store_at(path: &Path) -> Result<MemoryStore, RequestFailure> {
    let file = path.to_owned();
    crate::ipc::run_blocking(move || {
        prepare_owner_only(&file).map_err(|error| {
            crate::ipc::error::IpcError::internal(format!(
                "supervisor memory store {}: {error}",
                file.display()
            ))
        })
    })
    .await
    .map_err(|error| RequestFailure::new("STORAGE", error.message))?;
    MemoryStore::open(path).await.map_err(hub_failure)
}

/// Creates the store's directory and file, readable and writable by this user only on Unix
/// (SQLite gives its `-wal`/`-shm` files the database file's mode). On Windows the file inherits
/// the per-user data directory's ACL.
pub(crate) fn prepare_owner_only(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        options.open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    options.open(path)?;
    Ok(())
}

/// The memory store a new hub generation serves its memory and chat routes from: this
/// machine's store, after moving any rows left in `hub.sqlite` into it. Without a store (it
/// cannot be opened) the generation gets `MemoryStore::unavailable`: every memory read and write
/// fails, and [`status`] reports why. Memory is never served from `hub.sqlite`.
pub(crate) async fn on_generation_open(hub_pool: &ferryx_hub::goals::SqlitePool) -> MemoryStore {
    let store = match open_daemon_store().await {
        Ok(store) => store,
        Err(failure) => {
            tracing::warn!(
                code = %failure.code,
                message = %failure.message,
                "the supervisor memory store is not open; memory is unavailable in this generation"
            );
            return MemoryStore::unavailable();
        }
    };
    match sync::import_from_hub(hub_pool, &store).await {
        Ok(moved) if moved.applied > 0 => {
            tracing::info!(
                applied = moved.applied,
                "memory rows moved from hub.sqlite into the store"
            )
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "memory rows left in hub.sqlite were not moved into the store")
        }
    }
    store
}

/// Starts the memory exchange driver for the daemon's lifetime.
pub(crate) fn spawn_driver(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    let gateway = Arc::downgrade(&state);
    let driver = Driver {
        channel: Arc::new(LinkHolderChannel),
        ledger: Arc::new(StoreLedger::daemon()),
        paired: Box::new(|| super::holder_link::LINK.holder_paired()),
        on_applied: Box::new(move |applied| {
            if let Some(state) = gateway.upgrade() {
                emit_memory_changed(&state, applied);
            }
        }),
        wake: Arc::clone(&LOCAL_WRITE),
        status: Arc::clone(&STATUS),
    };
    tokio::spawn(driver.run())
}

/// What the exchange driver reports beyond the store's `memory_sync_peers` (last sync, last
/// error): the holder it skips for want of `supervisorMemorySyncV1`, and why the store did not
/// open, when it did not.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncStatus {
    pub holder_outdated: Option<String>,
    pub store_error: Option<StoreError>,
}

/// Why this machine's memory store is not open (a `RequestFailure`'s code and message).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoreError {
    pub code: String,
    pub message: String,
}

/// The daemon driver's [`SyncStatus`].
pub(crate) fn status() -> SyncStatus {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The supervisor snapshot's `hub.memorySync`: [`status`] and this store's sync peers.
pub(crate) async fn snapshot() -> Value {
    snapshot_of(status(), current_store().as_ref()).await
}

/// `{status, peers}` for `status` and `store` (no store, or peers that cannot be read: `[]`).
pub(crate) async fn snapshot_of(status: SyncStatus, store: Option<&MemoryStore>) -> Value {
    let peers = match store {
        Some(store) => sync::list_sync_peers(store).await.unwrap_or_else(|error| {
            tracing::debug!(%error, "memory sync peers not listed");
            Vec::new()
        }),
        None => Vec::new(),
    };
    json!({ "status": status, "peers": peers })
}

/// Tells the desktop and the machine socket that memory changed here (`applied` rows).
pub(crate) fn emit_memory_changed(state: &RemoteGatewayState, applied: usize) {
    let event = ChatEvent::MemoryChanged {
        applied: u32::try_from(applied).unwrap_or(u32::MAX),
    };
    let payload = match serde_json::to_value(&event) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::debug!(%error, "memoryChanged event not serialized");
            return;
        }
    };
    if let Some(services) = &state.machine_services {
        services.workspaces.machine_events.publish(
            ops::SUPERVISOR_CHAT_FRAME,
            None,
            None,
            payload.clone(),
        );
    }
    state.emit_desktop_event(ops::SUPERVISOR_CHAT_EVENT, payload);
}

fn require_store() -> Result<MemoryStore, RequestFailure> {
    current_store().ok_or_else(|| {
        RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor memory store is not open on this machine",
        )
    })
}

/// The writer id this machine stamps memory writes and exchange rounds with on every role: its
/// lease machine id (`local` only while it has no enrollment), never the hub's installed id,
/// which a standby does not have.
async fn writer_machine_id() -> String {
    #[cfg(test)]
    if let Some(id) = TEST_LEASE_MACHINE_ID.with(|slot| slot.borrow().clone()) {
        return id;
    }
    super::lease_machine_id().await
}

#[cfg(test)]
thread_local! {
    static TEST_LEASE_MACHINE_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`writer_machine_id`] answer `id` on this test thread.
#[cfg(test)]
pub(crate) fn use_test_lease_machine_id(id: Option<&str>) {
    TEST_LEASE_MACHINE_ID.with(|slot| *slot.borrow_mut() = id.map(str::to_owned));
}

/// [`MemoryBackend`] over [`current_store`]. Writes are stamped with [`writer_machine_id`] and
/// wake the exchange driver.
pub(crate) struct StoreMemoryBackend;

#[async_trait]
impl MemoryBackend for StoreMemoryBackend {
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure> {
        let store = require_store()?;
        let answer = run_memory_op(&store, op, &writer_machine_id().await).await?;
        if answer.wrote {
            LOCAL_WRITE.notify_one();
        }
        Ok(answer.value)
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        sync::apply_exchange(&require_store()?, request)
            .await
            .map_err(hub_failure)
    }
}

/// What an answered round did here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoundRecord {
    /// Rows the holder's page changed in this store.
    pub applied: usize,
    /// Another page is waiting on either side.
    pub more: bool,
}

impl From<ExchangeOutcome> for RoundRecord {
    fn from(outcome: ExchangeOutcome) -> Self {
        Self {
            applied: outcome.applied,
            more: outcome.more,
        }
    }
}

/// The requester side of a round with one holder.
#[async_trait]
pub(crate) trait ExchangeLedger: Send + Sync + 'static {
    /// One prepared page, recorded by [`ExchangeLedger::complete`].
    type Round: Send;
    fn request(round: &Self::Round) -> &MemoryExchangeRequest;
    async fn prepare(&self, holder: &str) -> Result<Self::Round, RequestFailure>;
    async fn complete(
        &self,
        round: Self::Round,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure>;
    /// A round with `holder` got no answer; nothing moves.
    async fn fail(&self, holder: &str, error: &str);
}

/// [`ExchangeLedger`] over a memory store (`sync::prepare_exchange` and friends).
pub(crate) struct StoreLedger {
    /// `None`: the daemon's [`current_store`].
    store: Option<MemoryStore>,
    /// `None`: this machine's lease id. The holder records the machine it admitted, whatever
    /// this says.
    machine_id: Option<String>,
    /// `None`: `sync::EXCHANGE_PAGE_ROWS`.
    page_rows: Option<usize>,
}

impl StoreLedger {
    pub(crate) fn daemon() -> Self {
        Self {
            store: None,
            machine_id: None,
            page_rows: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn over(store: MemoryStore, machine_id: &str, page_rows: usize) -> Self {
        Self {
            store: Some(store),
            machine_id: Some(machine_id.to_owned()),
            page_rows: Some(page_rows),
        }
    }

    fn store(&self) -> Result<MemoryStore, RequestFailure> {
        match &self.store {
            Some(store) => Ok(store.clone()),
            None => require_store(),
        }
    }
}

#[async_trait]
impl ExchangeLedger for StoreLedger {
    type Round = PreparedExchange;

    fn request(round: &PreparedExchange) -> &MemoryExchangeRequest {
        &round.request
    }

    async fn prepare(&self, holder: &str) -> Result<PreparedExchange, RequestFailure> {
        let machine_id = match &self.machine_id {
            Some(id) => id.clone(),
            None => writer_machine_id().await,
        };
        sync::prepare_exchange(&self.store()?, &machine_id, holder, self.page_rows)
            .await
            .map_err(hub_failure)
    }

    async fn complete(
        &self,
        round: PreparedExchange,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure> {
        sync::complete_exchange(&self.store()?, round, answer)
            .await
            .map(RoundRecord::from)
            .map_err(hub_failure)
    }

    async fn fail(&self, holder: &str, error: &str) {
        let recorded = match self.store() {
            Ok(store) => sync::record_exchange_failure(&store, holder, error)
                .await
                .map_err(hub_failure),
            Err(failure) => Err(failure),
        };
        if let Err(failure) = recorded {
            tracing::debug!(code = %failure.code, "memory exchange failure not recorded");
        }
    }
}

/// Why a round did not complete.
#[derive(Debug)]
enum RoundError {
    /// Retry with backoff.
    Failed(RequestFailure),
    /// Nothing to do with this holder until it changes (no `supervisorMemorySyncV1`).
    Skipped,
}

/// The standby's exchange driver. Built by [`spawn_driver`]; tests build it with fakes.
pub(crate) struct Driver<L: ExchangeLedger> {
    pub channel: Arc<dyn HolderChannel>,
    pub ledger: Arc<L>,
    /// Whether this machine holds a usable grant on the holder (the link is up).
    pub paired: Box<dyn Fn() -> bool + Send + Sync>,
    /// Called with the rows a round applied here, when it applied any.
    pub on_applied: Box<dyn Fn(usize) + Send + Sync>,
    pub wake: Arc<Notify>,
    pub status: Arc<Mutex<SyncStatus>>,
}

impl<L: ExchangeLedger> Driver<L> {
    fn holder(&self) -> Option<String> {
        self.channel.holder().and_then(|holder| holder.machine_id)
    }

    fn set_outdated(&self, holder: Option<&str>) {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder_outdated = holder.map(str::to_owned);
    }

    /// Runs until the daemon ends.
    pub(crate) async fn run(self) {
        let mut followed = self.holder();
        let mut paired = (self.paired)();
        // A holder followed at start is exchanged with at once.
        let mut due = followed.is_some().then(Instant::now);
        let mut backoff: Option<Duration> = None;
        let mut next_watch = Instant::now() + WATCH;
        let mut next_tick = Instant::now() + TICK;
        loop {
            let wait_until = due;
            let round_due = async move {
                match wait_until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.wake.notified() => {
                    if backoff.is_none() && followed.is_some() {
                        let at = Instant::now() + DEBOUNCE;
                        due = Some(due.map_or(at, |current| current.min(at)));
                    }
                }
                () = tokio::time::sleep_until(next_watch) => {
                    next_watch = Instant::now() + WATCH;
                    let holder = self.holder();
                    let now_paired = (self.paired)();
                    let changed = holder != followed;
                    let linked_up = now_paired && !paired;
                    paired = now_paired;
                    if changed {
                        followed = holder;
                        backoff = None;
                        self.set_outdated(None);
                        due = followed.is_some().then(Instant::now);
                    } else if linked_up && followed.is_some() {
                        backoff = None;
                        due = Some(Instant::now());
                    }
                }
                () = tokio::time::sleep_until(next_tick) => {
                    next_tick = Instant::now() + TICK;
                    if backoff.is_none() && followed.is_some() {
                        due = Some(due.map_or_else(Instant::now, |current| current.min(Instant::now())));
                    }
                }
                () = round_due => {
                    due = None;
                    if let Some(holder) = followed.clone() {
                        match self.round(&holder).await {
                            Ok(_) | Err(RoundError::Skipped) => backoff = None,
                            Err(RoundError::Failed(failure)) => {
                                let delay = backoff.map_or(BACKOFF_FIRST, |last| (last * 2).min(BACKOFF_MAX));
                                tracing::debug!(code = %failure.code, ?delay, "memory exchange with the holder failed");
                                self.ledger.fail(&holder, &format!("{}: {}", failure.code, failure.message)).await;
                                backoff = Some(delay);
                                due = Some(Instant::now() + delay);
                            }
                        }
                    }
                }
            }
        }
    }

    /// One round with `holder`: pages until neither side has more. Returns the rows applied here.
    async fn round(&self, holder: &str) -> Result<usize, RoundError> {
        let outdated = self
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder_outdated
            .as_deref()
            == Some(holder);
        if outdated {
            return Err(RoundError::Skipped);
        }
        let mut applied = 0;
        for _ in 0..MAX_PAGES_PER_ROUND {
            let round = self
                .ledger
                .prepare(holder)
                .await
                .map_err(RoundError::Failed)?;
            let call = HolderCall::MemorySync(L::request(&round).clone());
            let answer = match self.channel.send(call).await {
                Ok(answer) => answer,
                Err(failure) if failure.code == ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED => {
                    tracing::warn!(
                        holder,
                        "the supervisor holder does not sync memory (no supervisorMemorySyncV1); \
                         memory stays local until it is upgraded or another machine holds the lease"
                    );
                    self.set_outdated(Some(holder));
                    return Err(RoundError::Skipped);
                }
                Err(failure) => return Err(RoundError::Failed(failure)),
            };
            // The holder changed while the page was in flight: its answer is not this holder's.
            if self.holder().as_deref() != Some(holder) {
                break;
            }
            let answer: MemoryExchangeResponse =
                serde_json::from_value(answer).map_err(|error| {
                    RoundError::Failed(RequestFailure::new(
                        "INTERNAL",
                        format!("the holder's memory exchange answer does not parse: {error}"),
                    ))
                })?;
            let record = self
                .ledger
                .complete(round, answer)
                .await
                .map_err(RoundError::Failed)?;
            applied += record.applied;
            if !record.more {
                break;
            }
        }
        if applied > 0 {
            (self.on_applied)(applied);
        }
        Ok(applied)
    }
}

#[cfg(test)]
#[path = "memory_sync_tests.rs"]
mod tests;
