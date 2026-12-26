//! Synced supervisor memory on every machine (plan `goat-supervisor-lease-chat-ui` rev 4, lane 7).
//!
//! - The store ([`reload_active_bot`]): `<data dir>/supervisor-memory.sqlite`, next to the chat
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
//! - A machine that hosts no bot runs the same driver for its `memorySyncGroup`, with the holder
//!   found by [`GroupHolderChannel`].
//! - Beside the exchange driver runs [`super::agent_memory`], which moves the memory of this
//!   machine's agent harnesses in and out of the same store; its rows travel in the same rounds,
//!   to a peer with `supervisorAgentMemorySyncV1` only.
//! - [`snapshot`]: the supervisor snapshot's `hub.memorySync` (`{status, peers, agentMemory}`), which
//!   `queryMemories` answers too, as `sync`: the memory panel shows it.
//!
//! Every memory write here is stamped with this machine's lease machine id
//! ([`writer_machine_id`]) through `ops::run_memory_op`, the function the hub's `run_op` uses.
//!
//! A round is `ferryx_hub::sync::prepare_exchange`, one `HolderCall::MemorySync`, then
//! `complete_exchange` (or `record_exchange_failure`): the cursors live in the store's
//! `memory_sync_peers`, and rows pulled from the holder are never pushed back to it.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(not(any(test, feature = "test-support")))]
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{self, hub_failure, ChatEvent, ChatOp};
use ferryx_hub::supervisor_home::{MachineSupervisors, SupervisorId, SupervisorsFileError};
use ferryx_hub::sync::{
    self, ExchangeOutcome, MemoryExchangeRequest, MemoryExchangeResponse, MemoryStore,
    PreparedExchange,
};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::agent_memory::{supported, HarnessStatus};
use super::chat_seams::{HolderChannel, LinkHolderChannel, MemoryBackend};
use super::group_holder::GroupHolderChannel;
use super::holder_forward::HolderCall;
use super::holder_link::Holder;
use crate::remote::state::RemoteGatewayState;

/// The one memory-op function the hub's `run_op` uses too; callers here pass the writer id.
pub use ferryx_hub::supervisor_chat::ops::run_memory_op;

/// The `default` bot's store file name in the Ferryx data directory (D23).
pub const STORE_FILE: &str = "supervisor-memory.sqlite";
/// A local write is exchanged this long after it, together with any write that follows it.
pub const DEBOUNCE: Duration = Duration::from_secs(1);
/// How often the driver looks at the holder and the link to it.
pub const WATCH: Duration = Duration::from_secs(1);
/// A round runs at least this often while a holder is followed.
pub const TICK: Duration = Duration::from_secs(60);
pub const BACKOFF_FIRST: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Pages one round exchanges at most; the next trigger continues.
const MAX_PAGES_PER_ROUND: usize = 64;

/// Which bot's memory store this daemon owns at startup (D8, D9, D23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryGroup {
    /// Open `bot`'s store at its D23 path (`hosted` = true when this machine hosts `bot`).
    Bot { bot: SupervisorId, hosted: bool },
    /// `hostedBot: null` and `memorySyncGroup: null`: open no store and sync nothing.
    None,
    /// `supervisors.json` cannot be read or is inconsistent; never fall back to `default`.
    Unreadable { code: &'static str, message: String },
}

fn memory_group_from(settings: Result<MachineSupervisors, SupervisorsFileError>) -> MemoryGroup {
    match settings {
        Ok(settings) => {
            if let Some(bot) = settings.effective_memory_sync_group().cloned() {
                let hosted = settings.hosts(&bot);
                MemoryGroup::Bot { bot, hosted }
            } else {
                MemoryGroup::None
            }
        }
        Err(error) => MemoryGroup::Unreadable {
            code: error.code(),
            message: error.to_string(),
        },
    }
}

async fn read_memory_group() -> MemoryGroup {
    #[cfg(any(test, feature = "test-support"))]
    let test_home = TEST_PATHS.with(|slot| slot.borrow().as_ref().map(|(home, _)| home.clone()));
    #[cfg(not(any(test, feature = "test-support")))]
    let test_home: Option<PathBuf> = None;

    let read = ferryx_foundation::blocking::run_blocking(move || {
        let home = test_home.or_else(ferryx_hub::hub_env::home_dir);
        Ok(match home {
            None => Ok(MachineSupervisors::default()),
            Some(home) => ferryx_hub::supervisor_home::load_supervisors_in(&home),
        })
    })
    .await;
    match read {
        Ok(settings) => memory_group_from(settings),
        Err(error) => MemoryGroup::Unreadable {
            code: "SUPERVISORS_FILE_UNREADABLE",
            message: error.message,
        },
    }
}

struct RunningDriver {
    bot: SupervisorId,
    /// Whether this machine hosts `bot` (it follows the lease) or only syncs with its group.
    hosted: bool,
    stop: watch::Sender<bool>,
    done: tokio::task::JoinHandle<()>,
}

/// What wakes the drivers of one bot.
#[derive(Clone, Default)]
struct Wakes {
    /// The exchange driver: every local memory write ([`StoreMemoryBackend`]) and agent row.
    exchange: Arc<Notify>,
    /// The agent memory driver: every agent row a peer sent.
    agent: Arc<Notify>,
}

#[cfg(any(test, feature = "test-support"))]
pub type TestDriverStarter =
    Arc<dyn Fn(SupervisorId, watch::Receiver<bool>) -> tokio::task::JoinHandle<()> + Send + Sync>;

#[cfg(not(any(test, feature = "test-support")))]
static STORES: LazyLock<RwLock<BTreeMap<SupervisorId, MemoryStore>>> =
    LazyLock::new(RwLock::default);
#[cfg(not(any(test, feature = "test-support")))]
static ACTIVE_BOT: LazyLock<RwLock<Option<SupervisorId>>> = LazyLock::new(RwLock::default);
/// Serializes opening and bot switching: daemon start, generation open, and `reload_active_bot`.
#[cfg(not(any(test, feature = "test-support")))]
static OPENING: LazyLock<Arc<tokio::sync::Mutex<()>>> =
    LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(())));
#[cfg(not(any(test, feature = "test-support")))]
static LOCAL_WRITES: LazyLock<Mutex<BTreeMap<SupervisorId, Wakes>>> = LazyLock::new(Mutex::default);
#[cfg(not(any(test, feature = "test-support")))]
static STATUSES: LazyLock<Mutex<BTreeMap<SupervisorId, Arc<Mutex<SyncStatus>>>>> =
    LazyLock::new(Mutex::default);
#[cfg(not(any(test, feature = "test-support")))]
static INACTIVE_STATUS: LazyLock<Mutex<SyncStatus>> = LazyLock::new(Mutex::default);
#[cfg(not(any(test, feature = "test-support")))]
static DRIVER: LazyLock<Mutex<Option<RunningDriver>>> = LazyLock::new(Mutex::default);
#[cfg(not(any(test, feature = "test-support")))]
static GATEWAY: LazyLock<RwLock<Option<std::sync::Weak<RemoteGatewayState>>>> =
    LazyLock::new(RwLock::default);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static STORES: std::cell::RefCell<BTreeMap<SupervisorId, MemoryStore>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
    static ACTIVE_BOT: std::cell::RefCell<Option<SupervisorId>> =
        const { std::cell::RefCell::new(None) };
    static OPENING: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));
    static LOCAL_WRITES: std::cell::RefCell<BTreeMap<SupervisorId, Wakes>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
    static STATUSES: std::cell::RefCell<BTreeMap<SupervisorId, Arc<Mutex<SyncStatus>>>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
    static INACTIVE_STATUS: std::cell::RefCell<SyncStatus> =
        std::cell::RefCell::new(SyncStatus::default());
    static DRIVER: std::cell::RefCell<Option<RunningDriver>> =
        const { std::cell::RefCell::new(None) };
    static GATEWAY: std::cell::RefCell<Option<std::sync::Weak<RemoteGatewayState>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_PATHS: std::cell::RefCell<Option<(PathBuf, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
    static TEST_DRIVER_STARTER: std::cell::RefCell<Option<TestDriverStarter>> =
        const { std::cell::RefCell::new(None) };
}

fn opening_lock() -> Arc<tokio::sync::Mutex<()>> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        Arc::clone(&OPENING)
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        OPENING.with(Arc::clone)
    }
}

/// Registers the daemon's [`RemoteGatewayState`] so [`reload_active_bot`] can start the exchange
/// driver whenever this machine hosts a bot.
pub fn register_gateway(gateway: std::sync::Weak<RemoteGatewayState>) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *GATEWAY.write().unwrap_or_else(|e| e.into_inner()) = Some(gateway);
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        GATEWAY.with(|slot| *slot.borrow_mut() = Some(gateway));
    }
}

fn registered_gateway() -> Option<Arc<RemoteGatewayState>> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        GATEWAY
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        GATEWAY.with(|slot| slot.borrow().as_ref().and_then(std::sync::Weak::upgrade))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn use_test_paths(paths: Option<(PathBuf, PathBuf)>) {
    TEST_PATHS.with(|slot| *slot.borrow_mut() = paths);
}

#[cfg(any(test, feature = "test-support"))]
pub fn use_test_driver_starter(starter: Option<TestDriverStarter>) {
    TEST_DRIVER_STARTER.with(|slot| *slot.borrow_mut() = starter);
}

fn set_active_bot(bot: Option<SupervisorId>) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *ACTIVE_BOT.write().unwrap_or_else(|e| e.into_inner()) = bot;
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        ACTIVE_BOT.with(|slot| *slot.borrow_mut() = bot);
    }
}

/// The bot whose memory store is active on this machine, or `None` when the machine neither
/// hosts a bot nor joins a `memorySyncGroup`, or when `supervisors.json` cannot be read. Never
/// falls back to `default`.
pub fn active_bot() -> Option<SupervisorId> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        ACTIVE_BOT.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        ACTIVE_BOT.with(|slot| slot.borrow().clone())
    }
}

fn set_store_for(bot: &SupervisorId, store: Option<MemoryStore>) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut stores = STORES.write().unwrap_or_else(|e| e.into_inner());
        match store {
            Some(store) => {
                stores.insert(bot.clone(), store);
            }
            None => {
                stores.remove(bot);
            }
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STORES.with(|stores| {
            let mut stores = stores.borrow_mut();
            match store {
                Some(store) => {
                    stores.insert(bot.clone(), store);
                }
                None => {
                    stores.remove(bot);
                }
            }
        });
    }
}

fn retain_stores_for(keep: Option<&SupervisorId>) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut stores = STORES.write().unwrap_or_else(|e| e.into_inner());
        stores.retain(|bot, _| keep == Some(bot));
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STORES.with(|stores| {
            stores.borrow_mut().retain(|bot, _| keep == Some(bot));
        });
    }
}

fn only_store_is(expected: Option<&SupervisorId>) -> bool {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let stores = STORES.read().unwrap_or_else(|e| e.into_inner());
        match expected {
            None => stores.is_empty(),
            Some(bot) => stores.len() == 1 && stores.contains_key(bot),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STORES.with(|stores| {
            let stores = stores.borrow();
            match expected {
                None => stores.is_empty(),
                Some(bot) => stores.len() == 1 && stores.contains_key(bot),
            }
        })
    }
}

/// Wakes the exchange driver for a memory write that did not go through [`StoreMemoryBackend`].
pub fn note_local_write() {
    if let Some(bot) = active_bot() {
        wake_for(&bot).notify_one();
    }
}

fn wake_for(bot: &SupervisorId) -> Arc<Notify> {
    wakes_for(bot).exchange
}

fn wakes_for(bot: &SupervisorId) -> Wakes {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut wakes = LOCAL_WRITES.lock().unwrap_or_else(|e| e.into_inner());
        wakes.entry(bot.clone()).or_default().clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        LOCAL_WRITES.with(|wakes| {
            let mut wakes = wakes.borrow_mut();
            wakes.entry(bot.clone()).or_default().clone()
        })
    }
}

fn status_arc_for(bot: &SupervisorId) -> Arc<Mutex<SyncStatus>> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut statuses = STATUSES.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(statuses.entry(bot.clone()).or_default())
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STATUSES.with(|statuses| {
            let mut statuses = statuses.borrow_mut();
            Arc::clone(statuses.entry(bot.clone()).or_default())
        })
    }
}

fn retain_statuses_for(keep: Option<&SupervisorId>) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut statuses = STATUSES.lock().unwrap_or_else(|e| e.into_inner());
        statuses.retain(|bot, _| keep == Some(bot));
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STATUSES.with(|statuses| {
            statuses.borrow_mut().retain(|bot, _| keep == Some(bot));
        });
    }
}

fn set_inactive_status(status: SyncStatus) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *INACTIVE_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        INACTIVE_STATUS.with(|slot| *slot.borrow_mut() = status);
    }
}

fn inactive_status() -> SyncStatus {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        INACTIVE_STATUS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        INACTIVE_STATUS.with(|slot| slot.borrow().clone())
    }
}

fn take_running_driver() -> Option<RunningDriver> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        DRIVER.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        DRIVER.with(|slot| slot.borrow_mut().take())
    }
}

fn set_running_driver(driver: RunningDriver) {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *DRIVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(driver);
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        DRIVER.with(|slot| *slot.borrow_mut() = Some(driver));
    }
}

fn driver_running_for(bot: Option<(&SupervisorId, bool)>) -> bool {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let guard = DRIVER.lock().unwrap_or_else(|e| e.into_inner());
        match (guard.as_ref(), bot) {
            (None, None) => true,
            (Some(driver), Some((bot, hosted))) => {
                &driver.bot == bot && driver.hosted == hosted && !driver.done.is_finished()
            }
            _ => false,
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        DRIVER.with(|slot| {
            let borrow = slot.borrow();
            match (borrow.as_ref(), bot) {
                (None, None) => true,
                (Some(driver), Some((bot, hosted))) => {
                    &driver.bot == bot && driver.hosted == hosted && !driver.done.is_finished()
                }
                _ => false,
            }
        })
    }
}

fn can_start_driver() -> bool {
    if registered_gateway().is_some() {
        return true;
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        return TEST_DRIVER_STARTER.with(|slot| slot.borrow().is_some());
    }
    #[allow(unreachable_code)]
    false
}

async fn stop_running_driver() {
    let Some(driver) = take_running_driver() else {
        return;
    };
    let _ = driver.stop.send(true);
    let _ = driver.done.await;
}

fn start_driver_for(bot: &SupervisorId, hosted: bool) {
    if driver_running_for(Some((bot, hosted))) {
        return;
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(starter) = TEST_DRIVER_STARTER.with(|slot| slot.borrow().clone()) {
        let (stop_tx, stop_rx) = watch::channel(false);
        let done = starter(bot.clone(), stop_rx);
        set_running_driver(RunningDriver {
            bot: bot.clone(),
            hosted,
            stop: stop_tx,
            done,
        });
        return;
    }
    let Some(state) = registered_gateway() else {
        return;
    };
    let (stop_tx, stop_rx) = watch::channel(false);
    let done = spawn_driver_for(bot.clone(), hosted, state, stop_rx);
    set_running_driver(RunningDriver {
        bot: bot.clone(),
        hosted,
        stop: stop_tx,
        done,
    });
}

/// The D23 store file name: `supervisor-memory.sqlite` for `default`,
/// `supervisor-memory-<id>.sqlite` otherwise.
pub fn store_file_name(bot: &SupervisorId) -> String {
    if bot.is_default() {
        STORE_FILE.to_owned()
    } else {
        format!("supervisor-memory-{}.sqlite", bot.as_str())
    }
}

/// The D23 store path under `data_dir` for `bot`.
pub fn store_path_in(data_dir: &Path, bot: &SupervisorId) -> PathBuf {
    data_dir.join(store_file_name(bot))
}

/// The memory stores in `data_dir` of bots other than `bot`: the groups this machine was in.
pub fn other_store_paths(
    data_dir: &Path,
    bot: &SupervisorId,
) -> std::io::Result<Vec<PathBuf>> {
    let own = store_file_name(bot);
    let mut others = Vec::new();
    for entry in std::fs::read_dir(data_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let store = name
            .to_str()
            .and_then(|name| {
                name.strip_prefix("supervisor-memory")?
                    .strip_suffix(".sqlite")
            })
            .is_some_and(|id| id.is_empty() || id.starts_with('-'));
        if store && name != own.as_str() {
            others.push(entry.path());
        }
    }
    others.sort();
    Ok(others)
}

/// Reloads the active bot's memory store and exchange driver from `supervisors.json`.
///
/// Under `OPENING`, this reads machine settings, stops any running driver, removes every store
/// that is not the new bot's from `STORES`, clears stale status entries of inactive bots,
/// updates `ACTIVE_BOT`, opens the new bot's store, and starts the driver, which reaches the
/// holder as the lease names it (hosted bot) or as the relay does (sync group only). Idempotent when the resolved group, open store, and driver state already match.
///
/// Used both at daemon startup (`spawn_chat_runtime`) and by the hub-only bot switch (`host` /
/// `unhost` on `psl/t5`). Missing `supervisors.json` resolves to `default`; `hostedBot: null`
/// with `memorySyncGroup: null` or an unreadable `supervisors.json` fails closed (`active_bot()`
/// becomes `None` with no fallback to `default`).
pub async fn reload_active_bot() -> Result<(), RequestFailure> {
    let lock = opening_lock();
    let _opening = lock.lock().await;
    reload_active_bot_locked().await.map(|_| ())
}

async fn reload_active_bot_locked() -> Result<MemoryGroup, RequestFailure> {
    let group = read_memory_group().await;
    match &group {
        MemoryGroup::Bot { bot, hosted } => {
            let same_bot = active_bot().as_ref() == Some(bot)
                && current_store_for(bot).is_some()
                && only_store_is(Some(bot));
            let running = driver_running_for(Some((bot, *hosted)));
            let driver_ok = running || !can_start_driver();
            if same_bot && driver_ok {
                return Ok(group);
            }

            if !running {
                stop_running_driver().await;
            }
            retain_stores_for(Some(bot));
            retain_statuses_for(Some(bot));
            set_inactive_status(SyncStatus::default());

            if current_store_for(bot).is_none() {
                let opened = match store_path_for(bot) {
                    Some(path) => open_store_at(&path).await,
                    None => Err(RequestFailure::new(
                        "SUPERVISOR_UNAVAILABLE",
                        "the Ferryx data directory cannot be resolved for the supervisor memory store",
                    )),
                };
                match opened {
                    Ok(store) => {
                        set_store_for(bot, Some(store));
                        set_store_error_for(bot, None);
                    }
                    Err(failure) => {
                        retain_stores_for(None);
                        retain_statuses_for(None);
                        set_active_bot(None);
                        set_inactive_status(SyncStatus {
                            store_error: Some(StoreError {
                                code: failure.code.to_string(),
                                message: failure.message.to_string(),
                            }),
                            ..SyncStatus::default()
                        });
                        return Err(failure);
                    }
                }
            } else {
                set_store_error_for(bot, None);
            }

            set_active_bot(Some(bot.clone()));
            start_driver_for(bot, *hosted);
            Ok(group)
        }
        MemoryGroup::None => {
            if active_bot().is_none()
                && only_store_is(None)
                && driver_running_for(None)
                && inactive_status() == SyncStatus::default()
            {
                return Ok(group);
            }
            stop_running_driver().await;
            retain_stores_for(None);
            retain_statuses_for(None);
            set_active_bot(None);
            set_inactive_status(SyncStatus::default());
            Ok(group)
        }
        MemoryGroup::Unreadable { code, message } => {
            stop_running_driver().await;
            retain_stores_for(None);
            retain_statuses_for(None);
            set_active_bot(None);
            let failure = RequestFailure::new(*code, message.clone());
            set_inactive_status(SyncStatus {
                store_error: Some(StoreError {
                    code: failure.code.to_string(),
                    message: failure.message.to_string(),
                }),
                ..SyncStatus::default()
            });
            Err(failure)
        }
    }
}

fn set_store_error_for(bot: &SupervisorId, failure: Option<&RequestFailure>) {
    let slot = status_arc_for(bot);
    slot.lock().unwrap_or_else(|e| e.into_inner()).store_error =
        failure.map(|failure| StoreError {
            code: failure.code.to_string(),
            message: failure.message.to_string(),
        });
}

/// The active memory store opened on this machine, if any.
pub fn current_store() -> Option<MemoryStore> {
    active_bot().and_then(|bot| current_store_for(&bot))
}

/// The memory store opened for `bot`, if any.
pub fn current_store_for(bot: &SupervisorId) -> Option<MemoryStore> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        STORES
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(bot)
            .cloned()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        STORES.with(|stores| stores.borrow().get(bot).cloned())
    }
}

/// `<data dir>/supervisor-memory.sqlite` for `default` or
/// `<data dir>/supervisor-memory-<id>.sqlite` otherwise (D23). Unit tests without [`TEST_PATHS`]
/// never open the machine's real store: a test that boots a hub generation gets
/// `MemoryStore::unavailable`, and store tests use [`open_store_at`] or [`use_test_paths`].
fn store_path_for(bot: &SupervisorId) -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        return TEST_PATHS
            .with(|slot| slot.borrow().as_ref().map(|(_, data)| data.clone()))
            .map(|dir| store_path_in(&dir, bot));
    }
    #[cfg(not(any(test, feature = "test-support")))]
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| store_path_in(&dir, bot))
}

/// Opens (creating owner-only) the store file at `path`.
pub async fn open_store_at(path: &Path) -> Result<MemoryStore, RequestFailure> {
    let file = path.to_owned();
    ferryx_foundation::blocking::run_blocking(move || {
        prepare_owner_only(&file).map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::internal(format!(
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
pub fn prepare_owner_only(path: &Path) -> std::io::Result<()> {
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
/// machine's hosted bot store, after moving any rows left in `hub.sqlite` into it. Without a
/// hosted bot or open store, the generation gets `MemoryStore::unavailable` (never falling back
/// to `default`) and [`status`] reports why. Memory is never served from `hub.sqlite`.
pub async fn on_generation_open(
    hub_pool: &ferryx_hub::goals::SqlitePool,
    launched: &SupervisorId,
) -> MemoryStore {
    let lock = opening_lock();
    let _opening = lock.lock().await;
    let bot = match reload_active_bot_locked().await {
        Ok(MemoryGroup::Bot { bot, hosted: true }) if bot == *launched => bot,
        Ok(MemoryGroup::Bot { bot, hosted: true }) => {
            tracing::warn!(%bot, %launched, "the hosted bot changed while its generation opened");
            return MemoryStore::unavailable();
        }
        Ok(MemoryGroup::Bot { bot, hosted: false }) => {
            tracing::warn!(
                bot = %bot,
                "this machine joins a memory sync group without hosting a bot; generation memory is unavailable"
            );
            return MemoryStore::unavailable();
        }
        Ok(MemoryGroup::None) => {
            tracing::warn!(
                "this machine hosts no supervisor bot; generation memory is unavailable"
            );
            return MemoryStore::unavailable();
        }
        Ok(MemoryGroup::Unreadable { .. }) => return MemoryStore::unavailable(),
        Err(failure) => {
            tracing::warn!(
                code = %failure.code,
                message = %failure.message,
                "the supervisor memory store is not open; memory is unavailable in this generation"
            );
            return MemoryStore::unavailable();
        }
    };
    let Some(store) = current_store_for(&bot) else {
        return MemoryStore::unavailable();
    };
    match sync::import_from_hub(hub_pool, &store).await {
        Ok(moved) if moved.applied > 0 => {
            tracing::info!(
                bot = %bot,
                applied = moved.applied,
                "memory rows moved from hub.sqlite into the store"
            )
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                bot = %bot,
                %error,
                "memory rows left in hub.sqlite were not moved into the store"
            )
        }
    }
    store
}

struct BotBoundHolderChannel {
    bot: SupervisorId,
    inner: Arc<dyn HolderChannel>,
}

#[async_trait]
impl HolderChannel for BotBoundHolderChannel {
    fn holder(&self) -> Option<Holder> {
        if active_bot().as_ref() != Some(&self.bot) {
            return None;
        }
        self.inner.holder()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        if active_bot().as_ref() != Some(&self.bot) {
            return Err(RequestFailure::new(
                super::SUPERVISOR_NOT_HOSTED,
                format!("bot {} is no longer active on this machine", self.bot),
            ));
        }
        let answer = self.inner.send(call).await?;
        if active_bot().as_ref() != Some(&self.bot) {
            return Err(RequestFailure::new(
                super::SUPERVISOR_NOT_HOSTED,
                format!(
                    "bot {} switched while a memory exchange was in flight",
                    self.bot
                ),
            ));
        }
        Ok(answer)
    }
}

/// Starts the memory drivers for `bot`, bound to `bot` and cancellable via `stop`: the exchange
/// with the holder and the sync of this machine's agent memory.
fn spawn_driver_for(
    bot: SupervisorId,
    hosted: bool,
    state: Arc<RemoteGatewayState>,
    stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let gateway = Arc::downgrade(&state);
    let paired_bot = bot.clone();
    let group = (!hosted).then(|| {
        Arc::new(GroupHolderChannel::new(
            bot.clone(),
            gateway.clone(),
            status_arc_for(&bot),
        ))
    });
    let inner: Arc<dyn HolderChannel> = match &group {
        Some(group) => Arc::clone(group) as Arc<dyn HolderChannel>,
        None => Arc::new(LinkHolderChannel),
    };
    let follow_stop = stop.clone();
    let agent_stop = stop.clone();
    let agent = current_store_for(&bot)
        .zip(store_path_for(&bot))
        .and_then(|(store, path)| {
            let wakes = wakes_for(&bot);
            Some(super::agent_memory::Shared {
                store,
                data_dir: path.parent()?.to_owned(),
                outgoing: wakes.exchange,
                incoming: wakes.agent,
                status: status_arc_for(&bot),
            })
        });
    let agent_bot = bot.clone();
    let driver = Driver {
        channel: Arc::new(BotBoundHolderChannel {
            bot: bot.clone(),
            inner,
        }),
        ledger: Arc::new(StoreLedger::for_bot(bot.clone())),
        paired: Box::new(move || {
            active_bot().as_ref() == Some(&paired_bot)
                && (!hosted || super::holder_link::LINK.holder_paired())
        }),
        on_applied: Box::new(move |applied| {
            if let Some(state) = gateway.upgrade() {
                emit_memory_changed(&state, applied);
            }
        }),
        wake: wake_for(&bot),
        status: status_arc_for(&bot),
        stop,
    };
    ferryx_foundation::task::spawn(async move {
        tokio::join!(
            driver.run(),
            async {
                if let Some(group) = group {
                    group.follow(follow_stop).await;
                }
            },
            async {
                if let Some(agent) = agent {
                    super::agent_memory::run_for(agent_bot, agent, agent_stop).await;
                }
            },
        );
    })
}

/// What the exchange driver reports beyond the store's `memory_sync_peers` (last sync, last
/// error): the holder it skips for want of `supervisorMemorySyncV1`, and why the store did not
/// open, when it did not.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub holder_outdated: Option<String>,
    pub store_error: Option<StoreError>,
    /// This machine hosts no bot and no reachable machine holds the bot of its group: the
    /// group's sync waits for one (D10).
    pub holder_offline: bool,
    /// Agent harnesses that sync here and that the holder does not sync: their rows wait.
    pub holder_unsupported: Vec<String>,
    /// The agent harnesses here: enabled or why not.
    pub harnesses: Vec<HarnessStatus>,
}

/// Why this machine's memory store is not open (a `RequestFailure`'s code and message).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreError {
    pub code: String,
    pub message: String,
}

/// The daemon driver's [`SyncStatus`] for its active bot, or the inactive/error status when no
/// bot is active (never a previous bot's status).
pub fn status() -> SyncStatus {
    match active_bot() {
        Some(bot) => status_for(&bot),
        None => inactive_status(),
    }
}

/// The [`SyncStatus`] for `bot`.
pub fn status_for(bot: &SupervisorId) -> SyncStatus {
    status_arc_for(bot)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The supervisor snapshot's `hub.memorySync`: [`status`] and this store's sync peers.
/// `agentMemory` counts the group's agent memories per harness and identity.
pub async fn snapshot() -> Value {
    let store = current_store();
    let mut snapshot = snapshot_of(status(), store.as_ref()).await;
    if let (Some(bot), Some(store)) = (active_bot(), store) {
        match sync::summary(&store, &bot).await {
            Ok(identities) => snapshot["agentMemory"] = json!(identities),
            Err(error) => tracing::debug!(%error, "agent memory not summarized"),
        }
    }
    snapshot
}

/// `{status, peers}` for `status` and `store` (no store, or peers that cannot be read: `[]`).
pub async fn snapshot_of(status: SyncStatus, store: Option<&MemoryStore>) -> Value {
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
pub fn emit_memory_changed(state: &RemoteGatewayState, applied: usize) {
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

fn require_store_for(bot: &SupervisorId) -> Result<MemoryStore, RequestFailure> {
    current_store_for(bot).ok_or_else(|| {
        RequestFailure::new(
            super::SUPERVISOR_NOT_HOSTED,
            format!("no supervisor memory store is open for bot {bot} on this machine"),
        )
    })
}

/// The writer id this machine stamps memory writes and exchange rounds with on every role: its
/// lease machine id (`local` only while it has no enrollment), never the hub's installed id,
/// which a standby does not have.
async fn writer_machine_id() -> String {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(id) = TEST_LEASE_MACHINE_ID.with(|slot| slot.borrow().clone()) {
        return id;
    }
    super::lease_machine_id().await
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_LEASE_MACHINE_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`writer_machine_id`] answer `id` on this test thread.
#[cfg(any(test, feature = "test-support"))]
pub fn use_test_lease_machine_id(id: Option<&str>) {
    TEST_LEASE_MACHINE_ID.with(|slot| *slot.borrow_mut() = id.map(str::to_owned));
}

/// [`MemoryBackend`] over this daemon's per-bot memory store map. Local memory ops hit the
/// active bot's store and wake its driver; peer exchanges are served only from the store for
/// `request.supervisor_id` (absent = `default`, missing = `SUPERVISOR_NOT_HOSTED`).
pub struct StoreMemoryBackend;

#[async_trait]
impl MemoryBackend for StoreMemoryBackend {
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure> {
        // Without a store the panel still shows why.
        if matches!(op, ChatOp::QueryMemories { .. })
            && super::admitted_is_hosted()
            && status().store_error.is_some()
        {
            return Ok(json!({ "memories": [], "sync": snapshot().await }));
        }
        // A request that lost its bot must not reach the next bot's store.
        let Some(bot) = active_bot().filter(|_| super::admitted_is_hosted()) else {
            return Err(RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the supervisor memory store is not open on this machine",
            ));
        };
        let store = current_store_for(&bot).ok_or_else(|| {
            RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the supervisor memory store is not open on this machine",
            )
        })?;
        let query = matches!(op, ChatOp::QueryMemories { .. });
        let mut answer = run_memory_op(&store, op, &writer_machine_id().await).await?;
        if answer.wrote {
            wake_for(&bot).notify_one();
        }
        if query {
            answer.value["sync"] = snapshot().await;
        }
        Ok(answer.value)
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        let bot = request
            .parse_supervisor_id()
            .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
        let store = require_store_for(&bot)?;
        let harnesses = supported(&status_for(&bot));
        let mut answer = sync::apply_exchange_with(&store, request, &harnesses)
            .await
            .map_err(hub_failure)?;
        if answer
            .agent_memory
            .as_ref()
            .is_some_and(|agent| agent.applied() > 0)
        {
            wakes_for(&bot).agent.notify_one();
        }
        answer.supervisor_id = Some(bot.as_str().to_owned());
        Ok(answer)
    }
}

/// What an answered round did here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundRecord {
    /// Rows the holder's page changed in this store.
    pub applied: usize,
    /// Another page is waiting on either side.
    pub more: bool,
}

impl From<ExchangeOutcome> for RoundRecord {
    fn from(outcome: ExchangeOutcome) -> Self {
        Self {
            applied: outcome.applied + outcome.agent_applied,
            more: outcome.more,
        }
    }
}

/// The requester side of a round with one holder.
#[async_trait]
pub trait ExchangeLedger: Send + Sync + 'static {
    /// One prepared page, recorded by [`ExchangeLedger::complete`].
    type Round: Send;
    fn request(round: &Self::Round) -> &MemoryExchangeRequest;
    fn expected_bot(&self, _round: &Self::Round) -> SupervisorId {
        SupervisorId::default()
    }
    async fn prepare(&self, holder: &str) -> Result<Self::Round, RequestFailure>;
    async fn complete(
        &self,
        round: Self::Round,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure>;
    /// A round with `holder` got no answer; nothing moves.
    async fn fail(&self, holder: &str, error: &str);
}

/// [`ExchangeLedger`] over a memory store (`sync::prepare_exchange_for` and friends).
pub struct StoreLedger {
    /// The supervisor bot whose store and wire `supervisorId` this ledger owns.
    bot: SupervisorId,
    /// `None`: the daemon's store for [`Self::bot`].
    store: Option<MemoryStore>,
    /// `None`: this machine's lease id. The holder records the machine it admitted, whatever
    /// this says.
    machine_id: Option<String>,
    /// `None`: `sync::EXCHANGE_PAGE_ROWS`.
    page_rows: Option<usize>,
}

impl StoreLedger {
    pub fn for_bot(bot: SupervisorId) -> Self {
        Self {
            bot,
            store: None,
            machine_id: None,
            page_rows: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn over(store: MemoryStore, machine_id: &str, page_rows: usize) -> Self {
        Self::over_bot(SupervisorId::default(), store, machine_id, page_rows)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn over_bot(
        bot: SupervisorId,
        store: MemoryStore,
        machine_id: &str,
        page_rows: usize,
    ) -> Self {
        Self {
            bot,
            store: Some(store),
            machine_id: Some(machine_id.to_owned()),
            page_rows: Some(page_rows),
        }
    }

    fn store(&self) -> Result<MemoryStore, RequestFailure> {
        match &self.store {
            Some(store) => Ok(store.clone()),
            None => require_store_for(&self.bot),
        }
    }
}

#[async_trait]
impl ExchangeLedger for StoreLedger {
    type Round = PreparedExchange;

    fn request(round: &PreparedExchange) -> &MemoryExchangeRequest {
        &round.request
    }

    fn expected_bot(&self, _round: &PreparedExchange) -> SupervisorId {
        self.bot.clone()
    }

    async fn prepare(&self, holder: &str) -> Result<PreparedExchange, RequestFailure> {
        let machine_id = match &self.machine_id {
            Some(id) => id.clone(),
            None => writer_machine_id().await,
        };
        sync::prepare_exchange_for(
            &self.store()?,
            &self.bot,
            &machine_id,
            holder,
            self.page_rows,
            &supported(&status_for(&self.bot)),
        )
        .await
        .map_err(hub_failure)
    }

    async fn complete(
        &self,
        round: PreparedExchange,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure> {
        let offered = round.request.agent_memory.iter();
        let unsupported = offered
            .flat_map(|offer| &offer.harnesses)
            .map(|push| push.harness.clone())
            .filter(|harness| {
                !answer
                    .agent_memory
                    .iter()
                    .flat_map(|agent| &agent.harnesses)
                    .any(|page| page.harness == *harness)
            })
            .collect();
        let outcome = sync::complete_exchange(&self.store()?, round, answer)
            .await
            .map_err(hub_failure)?;
        status_arc_for(&self.bot)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder_unsupported = unsupported;
        if outcome.agent_applied > 0 {
            wakes_for(&self.bot).agent.notify_one();
        }
        Ok(outcome.into())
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
    /// The driver was stopped (e.g. bot switch / unhost).
    Stopped,
}

pub async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The standby's exchange driver. Built by [`spawn_driver_for`]; tests build it with fakes.
pub struct Driver<L: ExchangeLedger> {
    pub channel: Arc<dyn HolderChannel>,
    pub ledger: Arc<L>,
    /// Whether this machine holds a usable grant on the holder (the link is up).
    pub paired: Box<dyn Fn() -> bool + Send + Sync>,
    /// Called with the rows a round applied here, when it applied any.
    pub on_applied: Box<dyn Fn(usize) + Send + Sync>,
    pub wake: Arc<Notify>,
    pub status: Arc<Mutex<SyncStatus>>,
    pub stop: watch::Receiver<bool>,
}

impl<L: ExchangeLedger> Driver<L> {
    fn holder(&self) -> Option<String> {
        self.channel.holder().and_then(|holder| holder.machine_id)
    }

    /// What the driver found out about the holder it follows, or nothing about a new one.
    fn set_outdated(&self, holder: Option<&str>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.holder_outdated = holder.map(str::to_owned);
        status.holder_unsupported.clear();
    }

    /// Runs until the daemon ends or `stop` is signalled.
    pub async fn run(self) {
        if *self.stop.borrow() {
            return;
        }
        let mut stop = self.stop.clone();
        let mut followed = self.holder();
        let mut paired = (self.paired)();
        // A holder followed at start is exchanged with at once.
        let mut due = followed.is_some().then(Instant::now);
        let mut backoff: Option<Duration> = None;
        let mut next_watch = Instant::now() + WATCH;
        let mut next_tick = Instant::now() + TICK;
        loop {
            if *self.stop.borrow() {
                return;
            }
            let wait_until = due;
            let round_due = async move {
                match wait_until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = wait_stop(&mut stop) => return,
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
                            Err(RoundError::Stopped) => return,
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
        if *self.stop.borrow() {
            return Err(RoundError::Stopped);
        }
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
        let mut stop = self.stop.clone();
        for _ in 0..MAX_PAGES_PER_ROUND {
            if *stop.borrow() {
                break;
            }
            let round = self
                .ledger
                .prepare(holder)
                .await
                .map_err(RoundError::Failed)?;
            let call = HolderCall::MemorySync(L::request(&round).clone());
            let send_result = tokio::select! {
                biased;
                () = wait_stop(&mut stop) => {
                    if applied > 0 {
                        (self.on_applied)(applied);
                    }
                    return Err(RoundError::Stopped);
                }
                res = self.channel.send(call) => res,
            };
            let answer = match send_result {
                Ok(answer) => answer,
                Err(failure)
                    if failure.code == ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED
                        || failure.code
                            == ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD =>
                {
                    tracing::warn!(
                        holder,
                        code = %failure.code,
                        "the supervisor holder does not sync this bot's memory; \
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
            let expected = self.ledger.expected_bot(&round);
            if !answer.matches_supervisor_id(&expected) {
                return Err(RoundError::Failed(RequestFailure::new(
                    super::SUPERVISOR_NOT_HOSTED,
                    format!(
                        "the holder answered memory exchange for {:?}, expected {expected}",
                        answer.supervisor_id
                    ),
                )));
            }
            let record = self
                .ledger
                .complete(round, answer)
                .await
                .map_err(RoundError::Failed)?;
            applied += record.applied;
            if !record.more || *stop.borrow() {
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
