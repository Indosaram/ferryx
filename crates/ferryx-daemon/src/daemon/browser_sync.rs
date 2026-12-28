//! Daemon-owned browser sync loop and `BrowserLibrary` service (`browserSyncV1`).
//!
//! Responsibilities:
//! * Owns `<data>/browser/` (`BrowserLibrary`: bookmarks and history) and the settings clocks
//!   (`state.sqlite`) alongside `BrowserRegistryService` (`registry.sqlite`).
//! * Runs one long-poll sync loop (`waitMs = 25_000`), debouncing local changes by 300 ms,
//!   falling back to 30 s polling on servers without `"longPoll"` in `SyncMeta.features`, and
//!   retaining 30 s .. 30 min exponential backoff on transient failures.
//! * Holds `<data>/browser/sync.lock` around the active loop so at most one process ever syncs a
//!   data directory.
//! * Pauses immediately (waiting for any in-flight cycle to finish saving, closing `BrowserLibrary`,
//!   and releasing `sync.lock`) while an older desktop app without `browserSyncV1` is attached (or
//!   `appSeen == Old` while that app is running), and reloads `BrowserLibrary` from disk + pulls
//!   the daemon-only cursor before pushing once that app leaves.
//! * Auto-joins silently ONLY when all four conditions hold:
//!   (1) the account already has a sync key,
//!   (2) this machine's vault device is approved and can unseal the sync key (or already has it),
//!   (3) persisted `sync_opt_out == false`,
//!   (4) the signed-in account matches the account these tabs belong to (otherwise `accountMismatch`).
//!   Otherwise stays in `needsKey` (or `disabled` / `signedOut` / `offline`).
//! * Never logs recovery secrets, keys, cookies, URLs, titles, or page text.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex, Notify};

use crate::browser::library::bookmarks::{
    Bookmark, BookmarkError, BookmarkFolder, BookmarkTree, ImportedBookmark, LoadOutcome, BAR_ROOT,
};
use crate::browser::library::history::{HistoryEntry, ImportedVisit};
use crate::browser::library::recorder::HistoryRecorder;
use crate::browser::library::{suggest, BrowserLibrary};
use crate::browser::sync::keys::{self, EnableOutcome};
use crate::browser::sync::lock::SyncLockFile;
use crate::browser::sync::model::{sanitize_spaces, TabSpace, TabsRecord};
use crate::browser::sync::state::{LastError, SyncConfig, SyncState};
use crate::browser::sync::transport::{
    HttpSyncServer, InProcessVaultOwner, KeyBroker, KeySlot, OsKeySlot, SyncServer, VaultKeyBroker,
};
use crate::browser::sync::{engine, now_ms, SharedSyncBackend, SyncContext, SyncError, SyncReport};
use crate::daemon::browser_registry::BrowserRegistryService;
use crate::daemon::protocol::{
    AppSeenState, BrowserLibraryOp, BrowserSyncLifecycleState, BrowserSyncOp, DaemonRemoteEvent,
    BROWSER_SYNC_PAUSED_OLD_APP_CODE, DAEMON_EVENT_BROWSER_LIBRARY_CHANGED,
    DAEMON_EVENT_BROWSER_SYNC_CHANGED,
};
use crate::vault::policy_sync::VaultPolicySyncHook;
use crate::vault::VaultBrokerSlot;
use ferryx_browser_host::vault_account_mailbox::{
    UnifiedRemovalOutcome, VaultAccountMailbox, VaultAwareSharedBackend, VaultPolicyHook,
    VaultSyncStatusReport,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_remote_core::browser_sync::SyncMeta;

/// Server long-poll wait duration in milliseconds (`GET /changes?waitMs=25000`).
pub const LONG_POLL_WAIT_MS: u64 = 25_000;
/// Local edit debounce before pushing to the sync server.
pub const LOCAL_PUSH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Fallback poll interval when the server does not advertise `"longPoll"` in `SyncMeta.features`.
pub const POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(30);
/// First transient failure backoff delay.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(30);
/// Maximum transient failure backoff delay.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Retry wait when `<data>/browser/sync.lock` is currently held by another process.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const FEED_PAGE: usize = 500;
const LEGACY_MIGRATION_KEY: &str = "ferryx.browser.history.localStorageMigrated";

/// Configurable loop timings (production uses the constants above; tests may shorten waits).
#[derive(Debug, Clone, Copy)]
pub struct LoopTimings {
    pub long_poll_wait_ms: u64,
    pub local_push_debounce: Duration,
    pub poll_fallback_interval: Duration,
    pub first_backoff: Duration,
    pub max_backoff: Duration,
    pub lock_retry_interval: Duration,
}

impl LoopTimings {
    #[must_use]
    pub const fn production() -> Self {
        Self {
            long_poll_wait_ms: LONG_POLL_WAIT_MS,
            local_push_debounce: LOCAL_PUSH_DEBOUNCE,
            poll_fallback_interval: POLL_FALLBACK_INTERVAL,
            first_backoff: FIRST_BACKOFF,
            max_backoff: MAX_BACKOFF,
            lock_retry_interval: LOCK_RETRY_INTERVAL,
        }
    }

    #[must_use]
    pub fn backoff(&self, failures: u32) -> Duration {
        let factor = 2u32.saturating_pow(failures.saturating_sub(1).min(16));
        self.first_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }
}

/// Exponential backoff delay (30 s .. 30 min) after `failures` consecutive transient errors.
#[must_use]
pub fn sync_backoff(failures: u32) -> Duration {
    LoopTimings::production().backoff(failures)
}

pub type ServerFactory =
    Arc<dyn Fn() -> Result<(Arc<dyn SyncServer>, String), SyncError> + Send + Sync>;
pub type BrokerFactory = Arc<dyn Fn() -> Arc<dyn KeyBroker> + Send + Sync>;
pub type KeySlotFactory = Arc<dyn Fn(&Path) -> Arc<dyn KeySlot> + Send + Sync>;
pub type OldAppRunningProbe = Arc<dyn Fn() -> bool + Send + Sync>;
pub type SignedInProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Injectable transport/storage dependencies so tests run 100% hermetically without touching the
/// user's account session file or OS keystore.
#[derive(Clone)]
pub struct SyncProviders {
    pub server_factory: ServerFactory,
    pub broker_factory: BrokerFactory,
    pub key_slot_factory: KeySlotFactory,
    pub signed_in_probe: SignedInProbe,
    pub old_app_running_probe: OldAppRunningProbe,
    pub shared_override: Option<Arc<dyn SharedSyncBackend>>,
    pub timings: LoopTimings,
}

impl SyncProviders {
    /// Production providers backed by the stored account session, the daemon's in-process vault
    /// broker, and the platform OS keystore.
    #[must_use]
    pub fn production(vault: Arc<VaultBrokerSlot>) -> Self {
        let server_factory: ServerFactory = Arc::new(|| {
            let (server, origin) = HttpSyncServer::from_account_session()?;
            Ok((Arc::new(server) as Arc<dyn SyncServer>, origin))
        });
        let broker_factory: BrokerFactory =
            Arc::new(move || match tokio::runtime::Handle::try_current() {
                Ok(handle) => Arc::new(VaultKeyBroker::new(InProcessVaultOwner::new(
                    Arc::clone(&vault),
                    handle,
                ))) as Arc<dyn KeyBroker>,
                Err(_) => Arc::new(VaultKeyBroker::new(
                    crate::browser::vault::owner_client::DaemonOwner::new(),
                )) as Arc<dyn KeyBroker>,
            });
        let key_slot_factory: KeySlotFactory =
            Arc::new(|sync_dir| Arc::new(OsKeySlot::new(sync_dir)) as Arc<dyn KeySlot>);
        let signed_in_probe: SignedInProbe =
            Arc::new(|| ferryx_remote_core::enroll_client::load_account_session().is_some());
        let old_app_running_probe: OldAppRunningProbe = Arc::new(|| false);
        Self {
            server_factory,
            broker_factory,
            key_slot_factory,
            signed_in_probe,
            old_app_running_probe,
            shared_override: None,
            timings: LoopTimings::production(),
        }
    }
}

/// Wire status returned by `BrowserSyncOp::Status` (a backward-compatible superset of desktop
/// `SyncStatusView`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonBrowserSyncStatus {
    pub signed_in: bool,
    pub enabled: bool,
    pub has_key: bool,
    pub account_id: String,
    pub device_id: String,
    pub device_name: String,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<LastError>,
    pub state: BrowserSyncLifecycleState,
    pub opted_out: bool,
    pub daemon_cursor: i64,
    pub state_cursor: i64,
    pub paused_by_old_app: bool,
    pub long_poll_supported: bool,
    pub lock_held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unseen_collections: BTreeMap<String, i64>,
    #[serde(default)]
    pub vault_account_sync_enabled: bool,
    #[serde(default)]
    pub vault_rotation_pending: bool,
}

/// Wire bookmark view returned by bookmark read/mutate ops (matches desktop `BookmarksView`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonBookmarksView {
    pub tree: BookmarkTree,
    pub recovery: Option<String>,
}

/// Wire legacy history migration result (matches desktop `LegacyMigration`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonLegacyMigration {
    pub imported: usize,
    pub already_migrated: bool,
}

#[derive(Debug, Clone)]
struct RuntimeSyncState {
    lifecycle: BrowserSyncLifecycleState,
    long_poll_supported: bool,
    previous_account_id: Option<String>,
    consecutive_failures: u32,
}

impl Default for RuntimeSyncState {
    fn default() -> Self {
        Self {
            lifecycle: BrowserSyncLifecycleState::Disabled,
            long_poll_supported: false,
            previous_account_id: None,
            consecutive_failures: 0,
        }
    }
}

/// RAII guard for one desktop `SubscribeRemoteEvents` attachment.
///
/// While at least one un-aware (`!browser_sync_aware`) desktop stream is open, the daemon keeps
/// `BrowserLibrary` closed and sync paused with `sync.lock` released. Dropping or calling
/// [`Self::detach`] releases the attachment and resumes daemon sync once no un-aware app remains.
pub struct DesktopSyncAttachmentGuard {
    service: Option<Arc<DaemonBrowserSyncService>>,
    browser_sync_aware: bool,
}

impl DesktopSyncAttachmentGuard {
    /// Cleanly detaches this desktop stream, reloading `BrowserLibrary` and resuming daemon sync
    /// if this was the last un-aware app attached.
    pub async fn detach(mut self) {
        if let Some(service) = self.service.take() {
            service.on_desktop_detached(self.browser_sync_aware).await;
        }
    }
}

impl Drop for DesktopSyncAttachmentGuard {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.on_desktop_detached_sync(self.browser_sync_aware);
        }
    }
}

/// Daemon-owned browser sync and `BrowserLibrary` service (`browserSyncV1`).
pub struct DaemonBrowserSyncService {
    data_dir: PathBuf,
    library: Arc<BrowserLibrary>,
    registry: Arc<BrowserRegistryService>,
    remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    providers: SyncProviders,
    vault_mailbox: Option<Arc<VaultAccountMailbox>>,
    history_recorder: HistoryRecorder,
    suggest_http_client: OnceLock<Result<reqwest::Client, String>>,
    available: AtomicBool,
    unaware_desktop_count: AtomicUsize,
    aware_desktop_count: AtomicUsize,
    old_app_running_override: AtomicBool,
    handover_paused: AtomicBool,
    pause_tx: watch::Sender<bool>,
    local_change_notify: Arc<Notify>,
    immediate_wake: Arc<Notify>,
    shutdown_notify: Arc<Notify>,
    shutdown_flag: AtomicBool,
    loop_started: AtomicBool,
    loop_task: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    cycle_mutex: Arc<AsyncMutex<()>>,
    sync_lock: Arc<StdMutex<Option<SyncLockFile>>>,
    runtime_state: parking_lot::Mutex<RuntimeSyncState>,
}

impl DaemonBrowserSyncService {
    /// Creates a production daemon browser sync service sharing `registry` and `vault`.
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        registry: Arc<BrowserRegistryService>,
        vault: Arc<VaultBrokerSlot>,
        remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    ) -> Self {
        let mailbox = Arc::new(VaultAccountMailbox::for_broker_slot(Arc::clone(&vault)));
        let policy_hook: Arc<dyn VaultPolicyHook> =
            Arc::new(VaultPolicySyncHook::for_broker_slot(Arc::clone(&vault)));
        mailbox.set_policy_hook(Some(policy_hook));
        let service = Self::with_providers(
            data_dir,
            registry,
            remote_event_tx,
            SyncProviders::production(vault),
        )
        .with_vault_mailbox(mailbox);
        crate::vault::auto_sync::set_account_mailbox_wake(Some(Arc::clone(
            &service.local_change_notify,
        )));
        service
    }

    /// Creates a daemon browser sync service with explicit providers (used by hermetic tests).
    #[must_use]
    pub fn with_providers(
        data_dir: PathBuf,
        registry: Arc<BrowserRegistryService>,
        remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
        providers: SyncProviders,
    ) -> Self {
        let library = Arc::new(BrowserLibrary::new(data_dir.clone()));
        let (pause_tx, _) = watch::channel(false);
        Self {
            data_dir,
            library,
            registry,
            remote_event_tx,
            providers,
            vault_mailbox: None,
            history_recorder: HistoryRecorder::default(),
            suggest_http_client: OnceLock::new(),
            available: AtomicBool::new(true),
            unaware_desktop_count: AtomicUsize::new(0),
            aware_desktop_count: AtomicUsize::new(0),
            old_app_running_override: AtomicBool::new(false),
            handover_paused: AtomicBool::new(false),
            pause_tx,
            local_change_notify: Arc::new(Notify::new()),
            immediate_wake: Arc::new(Notify::new()),
            shutdown_notify: Arc::new(Notify::new()),
            shutdown_flag: AtomicBool::new(false),
            loop_started: AtomicBool::new(false),
            loop_task: AsyncMutex::new(None),
            cycle_mutex: Arc::new(AsyncMutex::new(())),
            sync_lock: Arc::new(StdMutex::new(None)),
            runtime_state: parking_lot::Mutex::new(RuntimeSyncState::default()),
        }
    }

    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    #[must_use]
    pub fn library(&self) -> &Arc<BrowserLibrary> {
        &self.library
    }

    #[must_use]
    pub fn registry(&self) -> &Arc<BrowserRegistryService> {
        &self.registry
    }

    /// Attaches a [`VaultAccountMailbox`] so the encrypted `vault` collection shares this
    /// daemon's long-poll loop, 300 ms debounce, daemon-only cursor/mirror, and unified machine
    /// removal flow.
    #[must_use]
    pub fn with_vault_mailbox(mut self, mailbox: Arc<VaultAccountMailbox>) -> Self {
        self.vault_mailbox = Some(mailbox);
        self
    }

    /// Returns the attached [`VaultAccountMailbox`], if configured.
    #[must_use]
    pub fn vault_mailbox(&self) -> Option<&Arc<VaultAccountMailbox>> {
        self.vault_mailbox.as_ref()
    }

    /// Whether this daemon currently advertises `browserSyncV1`.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    /// Whether `<data>/browser/sync.lock` is currently held by this daemon.
    #[must_use]
    pub fn holds_sync_lock(&self) -> bool {
        self.sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Whether daemon sync and `BrowserLibrary` are currently paused (old app attached or handover).
    #[must_use]
    pub fn is_paused(&self) -> bool {
        *self.pause_tx.borrow()
    }

    /// Notifies the background loop that local browser data changed (300 ms push debounce).
    pub fn notify_local_change(&self) {
        self.local_change_notify.notify_one();
    }

    /// Notifies the background loop that account session or vault readiness changed.
    pub fn notify_account_changed(&self) {
        self.immediate_wake.notify_one();
    }

    /// Updates whether an external old app process is running (evaluated alongside `appSeen: old`).
    pub async fn set_old_app_process_running(self: &Arc<Self>, running: bool) {
        self.old_app_running_override
            .store(running, Ordering::Release);
        self.refresh_old_app_pause().await;
    }

    fn sync_dir(&self) -> PathBuf {
        self.data_dir.join("browser").join("sync")
    }

    fn shared_backend(&self) -> Arc<dyn SharedSyncBackend> {
        let base = match &self.providers.shared_override {
            Some(override_backend) => Arc::clone(override_backend),
            None => self.registry.sync_backend(),
        };
        match &self.vault_mailbox {
            Some(mailbox) => Arc::new(VaultAwareSharedBackend::new(base, Arc::clone(mailbox))),
            None => base,
        }
    }

    fn build_context(&self) -> Result<(SyncContext, String), SyncError> {
        let (server, origin) = (self.providers.server_factory)()?;
        let broker = (self.providers.broker_factory)();
        let key_slot = (self.providers.key_slot_factory)(&self.sync_dir());
        Ok((
            SyncContext {
                data_dir: self.data_dir.clone(),
                library: Arc::clone(&self.library),
                server,
                broker,
                key_slot,
                shared: Some(self.shared_backend()),
            },
            origin,
        ))
    }

    fn is_old_app_process_running(&self) -> bool {
        self.old_app_running_override.load(Ordering::Acquire)
            || (self.providers.old_app_running_probe)()
    }

    async fn should_pause_for_old_app(&self) -> bool {
        if self.unaware_desktop_count.load(Ordering::Acquire) > 0 {
            return true;
        }
        if self.aware_desktop_count.load(Ordering::Acquire) > 0 {
            return false;
        }
        if self.is_old_app_process_running() {
            if let Ok(AppSeenState::Old) = self.registry.app_seen().await {
                return true;
            }
        }
        false
    }

    async fn should_pause(&self) -> bool {
        self.handover_paused.load(Ordering::Acquire)
            || self.shutdown_flag.load(Ordering::Acquire)
            || self.should_pause_for_old_app().await
    }

    /// Re-evaluates whether sync and `BrowserLibrary` must be paused for an older desktop app or
    /// handover. When transitioning to paused, waits for any in-flight `sync_once` to finish
    /// saving, closes `BrowserLibrary`, and releases `<data>/browser/sync.lock` before returning.
    pub async fn refresh_old_app_pause(&self) {
        let pause = self.should_pause().await;
        if pause {
            self.pause_tx.send_replace(true);
            let _cycle = self.cycle_mutex.lock().await;
            self.library.close();
            *self
                .sync_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            if self.should_pause_for_old_app().await {
                self.runtime_state.lock().lifecycle = BrowserSyncLifecycleState::PausedOldApp;
            }
        } else {
            let was_paused = *self.pause_tx.borrow();
            if was_paused {
                // Ensure `BrowserLibrary` reloads fresh bookmarks & history from disk after the
                // old app leaves, and wake the loop so it reacquires `sync.lock` and pulls the
                // daemon-only cursor before pushing.
                self.library.close();
                self.pause_tx.send_replace(false);
                self.immediate_wake.notify_one();
            }
        }
    }

    /// Records a newly attached desktop `SubscribeRemoteEvents` stream.
    ///
    /// If `browser_sync_aware` is `false` (an older app without `browserSyncV1`), this waits for
    /// any in-flight sync cycle to finish saving, closes `BrowserLibrary`, and releases
    /// `<data>/browser/sync.lock` before returning.
    pub async fn on_desktop_attached(
        self: &Arc<Self>,
        browser_sync_aware: bool,
    ) -> DesktopSyncAttachmentGuard {
        if browser_sync_aware {
            self.aware_desktop_count.fetch_add(1, Ordering::AcqRel);
        } else {
            self.unaware_desktop_count.fetch_add(1, Ordering::AcqRel);
        }
        self.refresh_old_app_pause().await;
        DesktopSyncAttachmentGuard {
            service: Some(Arc::clone(self)),
            browser_sync_aware,
        }
    }

    async fn on_desktop_detached(&self, browser_sync_aware: bool) {
        if browser_sync_aware {
            self.aware_desktop_count.fetch_sub(1, Ordering::AcqRel);
        } else {
            self.unaware_desktop_count.fetch_sub(1, Ordering::AcqRel);
        }
        self.refresh_old_app_pause().await;
    }

    fn on_desktop_detached_sync(&self, browser_sync_aware: bool) {
        if browser_sync_aware {
            self.aware_desktop_count.fetch_sub(1, Ordering::AcqRel);
        } else {
            self.unaware_desktop_count.fetch_sub(1, Ordering::AcqRel);
        }
        if !self.handover_paused.load(Ordering::Acquire)
            && !self.shutdown_flag.load(Ordering::Acquire)
            && self.unaware_desktop_count.load(Ordering::Acquire) == 0
            && !self.is_old_app_process_running()
        {
            self.library.close();
            self.pause_tx.send_replace(false);
            self.immediate_wake.notify_one();
        }
    }

    /// Pauses sync, releases `<data>/browser/sync.lock`, closes `BrowserLibrary`, and withdraws
    /// `browserSyncV1` before daemon handover commit.
    pub async fn pause_for_handover(&self) {
        self.available.store(false, Ordering::Release);
        self.handover_paused.store(true, Ordering::Release);
        self.pause_tx.send_replace(true);
        let _cycle = self.cycle_mutex.lock().await;
        self.library.close();
        *self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Resumes sync and re-advertises `browserSyncV1` if handover was aborted.
    pub async fn resume_after_abort(&self) {
        self.handover_paused.store(false, Ordering::Release);
        self.available.store(true, Ordering::Release);
        self.refresh_old_app_pause().await;
    }

    /// Stops the background sync loop, releases `<data>/browser/sync.lock`, and closes
    /// `BrowserLibrary` cleanly for daemon shutdown.
    pub async fn shutdown(&self) {
        self.available.store(false, Ordering::Release);
        self.shutdown_flag.store(true, Ordering::Release);
        self.pause_tx.send_replace(true);
        self.shutdown_notify.notify_waiters();
        let task = self.loop_task.lock().await.take();
        if let Some(handle) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        let _cycle = self.cycle_mutex.lock().await;
        self.library.close();
        *self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Starts the daemon's background browser sync loop (idempotent: starts at most once).
    pub fn start_background_loop(self: &Arc<Self>) {
        if self
            .loop_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let service = Arc::clone(self);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.loop_started.store(false, Ordering::Release);
            tracing::warn!("daemon browser sync loop not started: no async runtime");
            return;
        };
        let handle = runtime.spawn(ferryx_foundation::task::boxed(async move {
            service.run_background_loop().await;
        }));
        if let Ok(mut slot) = self.loop_task.try_lock() {
            *slot = Some(handle);
        }
    }

    async fn acquire_sync_lock(&self) -> Result<bool, SyncError> {
        if self.holds_sync_lock() {
            return Ok(true);
        }
        let data_dir = self.data_dir.clone();
        let lock_slot = Arc::clone(&self.sync_lock);
        ferryx_foundation::blocking::run_blocking(move || {
            let acquired = SyncLockFile::try_acquire(&data_dir).map_err(IpcError::from)?;
            match acquired {
                Some(guard) => {
                    *lock_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(guard);
                    Ok(true)
                }
                None => Ok(false),
            }
        })
        .await
        .map_err(|error| SyncError::Local(error.message))
    }

    fn release_sync_lock(&self) {
        *self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    async fn run_background_loop(self: Arc<Self>) {
        let mut pause_rx = self.pause_tx.subscribe();
        let registry_notify = self.registry.change_notify();
        let timings = self.providers.timings;

        loop {
            if self.shutdown_flag.load(Ordering::Acquire) {
                break;
            }
            // Refresh pause state (checks `appSeen == Old` + old app running as well as attached
            // un-aware desktop streams and handover pause).
            self.refresh_old_app_pause().await;
            if *pause_rx.borrow() {
                {
                    let _cycle = self.cycle_mutex.lock().await;
                    self.release_sync_lock();
                    self.library.close();
                }
                tokio::select! {
                    _ = self.shutdown_notify.notified() => break,
                    changed = pause_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
                continue;
            }

            // Acquire `<data>/browser/sync.lock` around the active loop so at most one process
            // ever syncs this data directory.
            match self.acquire_sync_lock().await {
                Ok(true) => {}
                Ok(false) => {
                    tokio::select! {
                        _ = self.shutdown_notify.notified() => break,
                        _ = pause_rx.changed() => continue,
                        _ = self.immediate_wake.notified() => continue,
                        () = tokio::time::sleep(timings.lock_retry_interval) => continue,
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not acquire browser sync.lock");
                    tokio::select! {
                        _ = self.shutdown_notify.notified() => break,
                        _ = pause_rx.changed() => continue,
                        () = tokio::time::sleep(timings.first_backoff) => continue,
                    }
                }
            }

            // Run one sync cycle (auto-joins if eligible, pulls daemon cursor before pushing).
            let step = self.run_loop_cycle().await;
            if self.shutdown_flag.load(Ordering::Acquire) || *pause_rx.borrow() {
                continue;
            }

            match step {
                LoopStep::Synced {
                    server,
                    cursor,
                    long_poll,
                } => {
                    if long_poll {
                        // Hold ONE parked long-poll (`waitMs = 25_000`) while collecting local changes
                        // for 300 ms from the first one: later wakes never move the deadline, so a
                        // steady stream of them cannot hold a push back. Dropping the long-poll future cancels the HTTP request
                        // immediately on local push, pause, or shutdown.
                        let mut poll_fut = Arc::clone(&server).changes_wait_async(
                            cursor,
                            FEED_PAGE,
                            timings.long_poll_wait_ms,
                        );
                        let mut debounce_deadline: Option<tokio::time::Instant> = None;

                        loop {
                            let sleep_until_debounce = async {
                                match debounce_deadline {
                                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                                    None => std::future::pending::<()>().await,
                                }
                            };
                            tokio::select! {
                                _ = self.shutdown_notify.notified() => break,
                                changed = pause_rx.changed() => {
                                    if changed.is_err() || *pause_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = self.immediate_wake.notified() => break,
                                _ = self.local_change_notify.notified() => {
                                    debounce_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timings.local_push_debounce);
                                }
                                _ = registry_notify.notified() => {
                                    debounce_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timings.local_push_debounce);
                                }
                                () = sleep_until_debounce => break,
                                poll_res = &mut poll_fut => {
                                    match poll_res {
                                        Ok(page) => {
                                            if !page.changes.is_empty() || debounce_deadline.is_some() {
                                                break;
                                            }
                                            // 25 s elapsed quietly; park the next long-poll.
                                            poll_fut = Arc::clone(&server).changes_wait_async(
                                                page.cursor.max(cursor),
                                                FEED_PAGE,
                                                timings.long_poll_wait_ms,
                                            );
                                        }
                                        Err(error) => {
                                            self.record_transient_or_terminal_error(&error).await;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        // Older server without `longPoll` in `SyncMeta.features`: poll every 30 s
                        // and push local changes after 300 ms debounce.
                        let poll_deadline =
                            tokio::time::Instant::now() + timings.poll_fallback_interval;
                        let mut debounce_deadline: Option<tokio::time::Instant> = None;
                        loop {
                            let next_deadline = match debounce_deadline {
                                Some(debounce) => debounce.min(poll_deadline),
                                None => poll_deadline,
                            };
                            tokio::select! {
                                _ = self.shutdown_notify.notified() => break,
                                changed = pause_rx.changed() => {
                                    if changed.is_err() || *pause_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = self.immediate_wake.notified() => break,
                                _ = self.local_change_notify.notified() => {
                                    debounce_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timings.local_push_debounce);
                                }
                                _ = registry_notify.notified() => {
                                    debounce_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timings.local_push_debounce);
                                }
                                () = tokio::time::sleep_until(next_deadline) => break,
                            }
                        }
                    }
                }
                LoopStep::Backoff(delay) => {
                    tokio::select! {
                        _ = self.shutdown_notify.notified() => break,
                        _ = pause_rx.changed() => {}
                        _ = self.immediate_wake.notified() => {}
                        () = tokio::time::sleep(delay) => {}
                    }
                }
                LoopStep::IdleWait(delay) => {
                    tokio::select! {
                        _ = self.shutdown_notify.notified() => break,
                        _ = pause_rx.changed() => {}
                        _ = self.immediate_wake.notified() => {}
                        _ = self.local_change_notify.notified() => {}
                        _ = registry_notify.notified() => {}
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
        self.release_sync_lock();
    }

    async fn record_transient_or_terminal_error(&self, error: &SyncError) {
        tracing::warn!(
            code = error.code(),
            transient = error.is_transient(),
            "daemon browser sync cycle error"
        );
        let data_dir = self.data_dir.clone();
        let err_clone = error.clone();
        let _ = ferryx_foundation::blocking::run_blocking(move || {
            if let Ok(state) = SyncState::open(&SyncState::default_path(&data_dir)) {
                record_error(&state, &err_clone);
            }
            Ok(())
        })
        .await;
        let mut rt = self.runtime_state.lock();
        if error.is_transient() {
            rt.consecutive_failures = rt.consecutive_failures.saturating_add(1);
            rt.lifecycle = BrowserSyncLifecycleState::Offline;
        } else {
            rt.consecutive_failures = 0;
            rt.lifecycle = match error {
                SyncError::NotSignedIn => BrowserSyncLifecycleState::SignedOut,
                SyncError::Disabled => BrowserSyncLifecycleState::Disabled,
                SyncError::AccountChanged => BrowserSyncLifecycleState::AccountMismatch,
                SyncError::NeedsKey | SyncError::KeyChanged => BrowserSyncLifecycleState::NeedsKey,
                _ => BrowserSyncLifecycleState::Offline,
            };
        }
        drop(rt);
        let ipc_error = IpcError::from(error.clone());
        self.emit_event(
            DAEMON_EVENT_BROWSER_SYNC_CHANGED,
            json!({ "error": ipc_error }),
        );
    }

    /// Runs one full daemon sync step (auto-join check + `sync_once`) and returns what the
    /// background loop should wait on next.
    async fn run_loop_cycle(&self) -> LoopStep {
        let _cycle = self.cycle_mutex.lock().await;
        if self.should_pause().await {
            self.library.close();
            self.release_sync_lock();
            self.runtime_state.lock().lifecycle = BrowserSyncLifecycleState::PausedOldApp;
            return LoopStep::IdleWait(self.providers.timings.poll_fallback_interval);
        }
        if !self.holds_sync_lock() {
            match self.acquire_sync_lock().await {
                Ok(true) => {}
                Ok(false) => return LoopStep::IdleWait(self.providers.timings.lock_retry_interval),
                Err(_) => return LoopStep::Backoff(self.providers.timings.first_backoff),
            }
        }

        let outcome = self.execute_cycle_locked().await;
        match outcome {
            Ok(CycleOutcome::Synced {
                report,
                server,
                cursor,
                long_poll,
                account_id,
            }) => {
                if !account_id.is_empty() {
                    let _ = self.registry.set_sync_account_id(Some(&account_id)).await;
                    let _ = self.registry.set_sync_enabled(true).await;
                }
                {
                    let mut rt = self.runtime_state.lock();
                    rt.lifecycle = BrowserSyncLifecycleState::Synced;
                    rt.long_poll_supported = long_poll;
                    rt.previous_account_id = None;
                    rt.consecutive_failures = 0;
                }
                self.announce_report(&report);
                LoopStep::Synced {
                    server,
                    cursor,
                    long_poll,
                }
            }
            Ok(CycleOutcome::Idle {
                lifecycle,
                previous_account_id,
            }) => {
                {
                    let mut rt = self.runtime_state.lock();
                    rt.lifecycle = lifecycle;
                    rt.previous_account_id = previous_account_id;
                    rt.consecutive_failures = 0;
                }
                LoopStep::IdleWait(self.providers.timings.poll_fallback_interval)
            }
            Err(error) => {
                self.record_transient_or_terminal_error(&error).await;
                if error.is_transient() {
                    let failures = self.runtime_state.lock().consecutive_failures;
                    let delay = if matches!(error, SyncError::Conflict) && failures <= 2 {
                        self.providers.timings.local_push_debounce
                    } else {
                        self.providers.timings.backoff(failures)
                    };
                    LoopStep::Backoff(delay)
                } else {
                    LoopStep::IdleWait(self.providers.timings.poll_fallback_interval)
                }
            }
        }
    }

    /// Executes one sync cycle with `cycle_mutex` and `sync.lock` held.
    async fn execute_cycle_locked(&self) -> Result<CycleOutcome, SyncError> {
        let data_dir = self.data_dir.clone();
        let library = Arc::clone(&self.library);
        let shared = self.shared_backend();
        let providers = self.providers.clone();
        let vault_mailbox = self.vault_mailbox.clone();

        ferryx_foundation::blocking::run_blocking(move || {
            let state =
                SyncState::open(&SyncState::default_path(&data_dir)).map_err(IpcError::from)?;
            let daemon_meta = shared.load_daemon_sync_meta().map_err(IpcError::from)?;
            let config = state.config().map_err(IpcError::from)?;

            // Explicit opt-out persists across daemon restarts and prevents auto-rejoin.
            if daemon_meta.sync_opt_out && !config.enabled {
                return Ok(Ok(CycleOutcome::Idle {
                    lifecycle: BrowserSyncLifecycleState::Disabled,
                    previous_account_id: None,
                }));
            }

            let (server, origin) = match (providers.server_factory)() {
                Ok(pair) => pair,
                Err(SyncError::NotSignedIn) => {
                    if config.enabled {
                        record_error(&state, &SyncError::NotSignedIn);
                    }
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::SignedOut,
                        previous_account_id: None,
                    }));
                }
                Err(error) => return Ok(Err(error)),
            };

            let broker = (providers.broker_factory)();
            let key_slot = (providers.key_slot_factory)(&data_dir.join("browser").join("sync"));
            let ctx = SyncContext {
                data_dir: data_dir.clone(),
                library: Arc::clone(&library),
                server: Arc::clone(&server),
                broker,
                key_slot,
                shared: Some(Arc::clone(&shared)),
            };

            let meta = match ctx.server.meta() {
                Ok(meta) => meta,
                Err(SyncError::NotSignedIn) => {
                    if config.enabled {
                        record_error(&state, &SyncError::NotSignedIn);
                    }
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::SignedOut,
                        previous_account_id: None,
                    }));
                }
                Err(error) => return Ok(Err(error)),
            };

            // Account ownership check: refuse silent switch to a different account.
            let owning_account = daemon_meta
                .sync_account_id
                .clone()
                .filter(|id| !id.is_empty())
                .or_else(|| (!config.account_id.is_empty()).then(|| config.account_id.clone()));
            if let Some(prev_account) = owning_account {
                if prev_account != meta.account_id {
                    record_error(&state, &SyncError::AccountChanged);
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::AccountMismatch,
                        previous_account_id: Some(prev_account),
                    }));
                }
            }

            // If not enabled yet, evaluate the 4-condition auto-join rule.
            if !config.enabled {
                if daemon_meta.sync_opt_out {
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::Disabled,
                        previous_account_id: None,
                    }));
                }
                let joined = match keys::try_auto_join_key(
                    &ctx,
                    &meta,
                    &origin,
                    &keys::default_device_name(),
                ) {
                    Ok(joined) => joined,
                    Err(error) => return Ok(Err(error)),
                };
                if !joined {
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::NeedsKey,
                        previous_account_id: None,
                    }));
                }
            }

            // Automatically resume any persisted pending machine-removal key rotation once the
            // account server is reachable again.
            if let Some(mailbox) = &vault_mailbox {
                if mailbox.has_pending_removal() {
                    match mailbox.resume_pending_removal(&ctx, false) {
                        Ok(Some(outcome)) if !outcome.rotation_pending => {
                            let long_poll =
                                meta.features.iter().any(|feature| feature == "longPoll");
                            let cursor = match engine::current_feed_cursor(&ctx) {
                                Ok(cursor) => cursor,
                                Err(error) => return Ok(Err(error)),
                            };
                            let report = SyncReport {
                                vault_changed: true,
                                ..SyncReport::default()
                            };
                            return Ok(Ok(CycleOutcome::Synced {
                                report,
                                server,
                                cursor,
                                long_poll,
                                account_id: meta.account_id,
                            }));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            record_error(&state, &error);
                            return Ok(Err(error));
                        }
                    }
                }
            }

            let report = match run_sync_with_key_follow(&ctx) {
                Ok(report) => report,
                Err(SyncError::Disabled) => {
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::Disabled,
                        previous_account_id: None,
                    }));
                }
                Err(SyncError::NeedsKey) => {
                    record_error(&state, &SyncError::NeedsKey);
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::NeedsKey,
                        previous_account_id: None,
                    }));
                }
                Err(SyncError::AccountChanged) => {
                    record_error(&state, &SyncError::AccountChanged);
                    return Ok(Ok(CycleOutcome::Idle {
                        lifecycle: BrowserSyncLifecycleState::AccountMismatch,
                        previous_account_id: Some(config.account_id),
                    }));
                }
                Err(error) => {
                    record_error(&state, &error);
                    return Ok(Err(error));
                }
            };

            let long_poll = meta.features.iter().any(|feature| feature == "longPoll");
            let cursor = match engine::current_feed_cursor(&ctx) {
                Ok(cursor) => cursor,
                Err(error) => return Ok(Err(error)),
            };
            Ok(Ok(CycleOutcome::Synced {
                report,
                server,
                cursor,
                long_poll,
                account_id: meta.account_id,
            }))
        })
        .await
        .map_err(|error| SyncError::Local(error.message))?
    }

    /// Runs one immediate sync cycle (also persists `sync_account_id` + `sync_enabled` on auto-join).
    pub async fn sync_now(&self) -> Result<Option<SyncReport>, IpcError> {
        if self.should_pause().await {
            return Err(IpcError::new(
                IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                "browser sync is paused while an older desktop app is running",
            ));
        }
        let cycle = self.cycle_mutex.lock().await;
        if self.should_pause().await {
            return Err(IpcError::new(
                IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                "browser sync is paused while an older desktop app is running",
            ));
        }
        let had_lock = self.holds_sync_lock();
        if !had_lock {
            let acquired = self.acquire_sync_lock().await.map_err(IpcError::from)?;
            if !acquired {
                return Err(IpcError::new(
                    IpcErrorCode::Custom("SYNC_LOCK_HELD".into()),
                    "another process is currently syncing this data directory",
                ));
            }
        }
        let result = self.execute_cycle_locked().await;
        if !had_lock && !self.loop_started.load(Ordering::Acquire) {
            self.release_sync_lock();
        }
        match result {
            Ok(CycleOutcome::Synced {
                report,
                long_poll,
                account_id,
                ..
            }) => {
                if !account_id.is_empty() {
                    let _ = self.registry.set_sync_account_id(Some(&account_id)).await;
                    let _ = self.registry.set_sync_enabled(true).await;
                }
                {
                    let mut rt = self.runtime_state.lock();
                    rt.lifecycle = BrowserSyncLifecycleState::Synced;
                    rt.long_poll_supported = long_poll;
                    rt.previous_account_id = None;
                    rt.consecutive_failures = 0;
                }
                self.announce_report(&report);
                drop(cycle);
                self.immediate_wake.notify_one();
                Ok(Some(report))
            }
            Ok(CycleOutcome::Idle {
                lifecycle,
                previous_account_id,
            }) => {
                {
                    let mut rt = self.runtime_state.lock();
                    rt.lifecycle = lifecycle;
                    rt.previous_account_id = previous_account_id;
                    rt.consecutive_failures = 0;
                }
                Ok(None)
            }
            Err(error) => {
                self.record_transient_or_terminal_error(&error).await;
                Err(IpcError::from(error))
            }
        }
    }

    /// Computes the current daemon browser sync status.
    pub async fn status(&self) -> Result<DaemonBrowserSyncStatus, IpcError> {
        let paused_by_old_app = self.should_pause_for_old_app().await;
        let lock_held = self.holds_sync_lock();
        let daemon_meta = self.registry.daemon_sync_meta().await.unwrap_or_default();
        let data_dir = self.data_dir.clone();
        let key_slot_factory = Arc::clone(&self.providers.key_slot_factory);
        let signed_in_probe = Arc::clone(&self.providers.signed_in_probe);
        let vault_mailbox = self.vault_mailbox.clone();

        let (
            signed_in,
            config,
            has_key,
            last_error,
            vault_account_sync_enabled,
            vault_rotation_pending,
        ) = ferryx_foundation::blocking::run_blocking(move || {
            let state =
                SyncState::open(&SyncState::default_path(&data_dir)).map_err(IpcError::from)?;
            let config = state.config().map_err(IpcError::from)?;
            let key_slot = key_slot_factory(&data_dir.join("browser").join("sync"));
            let has_key = config.enabled
                && !config.account_id.is_empty()
                && key_slot
                    .load(&config.account_id)
                    .map_err(IpcError::from)?
                    .is_some_and(|key| key.key_id() == config.key_id);
            let last_error = state.last_error().map_err(IpcError::from)?;
            let signed_in = signed_in_probe();
            let (vault_account_sync_enabled, vault_rotation_pending) = match &vault_mailbox {
                Some(mailbox) => (
                    mailbox.is_enabled_for_browser_sync(config.enabled),
                    mailbox.has_pending_removal(),
                ),
                None => (false, false),
            };
            Ok((
                signed_in,
                config,
                has_key,
                last_error,
                vault_account_sync_enabled,
                vault_rotation_pending,
            ))
        })
        .await?;

        let rt = self.runtime_state.lock().clone();
        let state = if paused_by_old_app {
            BrowserSyncLifecycleState::PausedOldApp
        } else if daemon_meta.sync_opt_out && !config.enabled {
            BrowserSyncLifecycleState::Disabled
        } else if !signed_in {
            BrowserSyncLifecycleState::SignedOut
        } else if rt.lifecycle == BrowserSyncLifecycleState::AccountMismatch
            || last_error
                .as_ref()
                .is_some_and(|e| e.code == SyncError::AccountChanged.code())
        {
            BrowserSyncLifecycleState::AccountMismatch
        } else if rt.lifecycle == BrowserSyncLifecycleState::Offline {
            BrowserSyncLifecycleState::Offline
        } else if config.enabled && has_key {
            BrowserSyncLifecycleState::Synced
        } else if config.enabled && !has_key {
            BrowserSyncLifecycleState::NeedsKey
        } else {
            rt.lifecycle
        };

        Ok(DaemonBrowserSyncStatus {
            signed_in,
            enabled: config.enabled,
            has_key,
            account_id: if !config.account_id.is_empty() {
                config.account_id
            } else {
                daemon_meta.sync_account_id.unwrap_or_default()
            },
            device_id: config.device_id,
            device_name: config.device_name,
            last_sync_at: config.last_sync_at.or(daemon_meta.last_sync_at),
            last_error,
            state,
            opted_out: daemon_meta.sync_opt_out,
            daemon_cursor: daemon_meta.daemon_cursor,
            state_cursor: config.cursor,
            paused_by_old_app,
            long_poll_supported: rt.long_poll_supported,
            lock_held,
            previous_account_id: rt.previous_account_id,
            unseen_collections: daemon_meta.unseen_collection_seq,
            vault_account_sync_enabled,
            vault_rotation_pending,
        })
    }

    /// Enables or disables `vault.accountSync`. Turning it off deletes the server's `vault`
    /// collection (`DELETE /api/account/v1/sync/collections/vault`) and clears local `vault`
    /// mirror entries.
    pub async fn set_vault_account_sync(&self, enabled: bool) -> Result<u64, IpcError> {
        let Some(mailbox) = self.vault_mailbox.clone() else {
            return Err(IpcError::new(
                IpcErrorCode::Custom("SYNC_VAULT_UNAVAILABLE".into()),
                "vault account mailbox is not attached to this daemon",
            ));
        };
        let cycle = self.cycle_mutex.lock().await;
        let ctx_opt = self.build_context().ok().map(|(ctx, _)| ctx);
        let shared = self.shared_backend();
        let deleted = ferryx_foundation::blocking::run_blocking(move || {
            mailbox
                .set_account_sync_enabled(ctx_opt.as_ref(), Some(shared.as_ref()), enabled)
                .map_err(IpcError::from)
        })
        .await?;
        drop(cycle);
        if enabled {
            self.immediate_wake.notify_one();
        }
        Ok(deleted)
    }

    /// Reads the live per-device vault sync status (`lastSync`, `route`, `pendingCount`,
    /// `accountSyncEnabled`, `rotationPending`).
    pub async fn vault_account_sync_status(&self) -> Result<VaultSyncStatusReport, IpcError> {
        let Some(mailbox) = self.vault_mailbox.clone() else {
            return Ok(VaultSyncStatusReport::default());
        };
        let data_dir = self.data_dir.clone();
        let key_slot_factory = Arc::clone(&self.providers.key_slot_factory);
        let shared = self.shared_backend();
        ferryx_foundation::blocking::run_blocking(move || {
            let state =
                SyncState::open(&SyncState::default_path(&data_dir)).map_err(IpcError::from)?;
            let config = state.config().map_err(IpcError::from)?;
            let key_slot = key_slot_factory(&data_dir.join("browser").join("sync"));
            let key = if config.enabled && !config.account_id.is_empty() {
                key_slot
                    .load(&config.account_id)
                    .map_err(IpcError::from)?
                    .filter(|k| k.key_id() == config.key_id)
            } else {
                None
            };
            mailbox
                .status_report(config.enabled, key.as_ref(), Some(shared.as_ref()), &[])
                .map_err(IpcError::from)
        })
        .await
    }

    /// Runs the unified 5-step machine removal across vault and browser sync with persisted
    /// resumable rotation state.
    pub async fn remove_machine(
        &self,
        device_id: &str,
        show_secret: bool,
    ) -> Result<UnifiedRemovalOutcome, IpcError> {
        let Some(mailbox) = self.vault_mailbox.clone() else {
            return Err(IpcError::new(
                IpcErrorCode::Custom("SYNC_VAULT_UNAVAILABLE".into()),
                "vault account mailbox is not attached to this daemon",
            ));
        };
        let cycle = self.cycle_mutex.lock().await;
        let (ctx, _) = self.build_context().map_err(IpcError::from)?;
        let device_id = device_id.to_owned();
        let outcome = ferryx_foundation::blocking::run_blocking(move || {
            mailbox
                .remove_machine(&ctx, &device_id, show_secret)
                .map_err(IpcError::from)
        })
        .await?;
        if outcome.recovery_secret_changed || outcome.rotation_pending {
            self.emit_event(
                DAEMON_EVENT_BROWSER_SYNC_CHANGED,
                json!({
                    "vaultRotationPending": outcome.rotation_pending,
                    "recoverySecretChanged": outcome.recovery_secret_changed,
                }),
            );
        }
        drop(cycle);
        self.immediate_wake.notify_one();
        Ok(outcome)
    }

    /// Dispatches one `DaemonRequest::BrowserSyncCall { op }`.
    pub async fn handle_sync_op(&self, op: BrowserSyncOp) -> Result<Value, IpcError> {
        match op {
            BrowserSyncOp::Status => {
                let status = self.status().await?;
                serde_json::to_value(status).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserSyncOp::Devices => {
                let _cycle = self.cycle_mutex.lock().await;
                let (ctx, _) = self.build_context().map_err(IpcError::from)?;
                let meta: SyncMeta = ferryx_foundation::blocking::run_blocking(move || {
                    ctx.server.meta().map_err(IpcError::from)
                })
                .await?;
                serde_json::to_value(meta).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserSyncOp::Enable {
                device_name,
                show_secret,
                adopt_different_account,
            } => {
                if self.should_pause().await {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                        "browser sync is paused while an older desktop app is running",
                    ));
                }
                let cycle = self.cycle_mutex.lock().await;
                let (ctx, origin) = self.build_context().map_err(IpcError::from)?;
                let daemon_meta = self.registry.daemon_sync_meta().await.unwrap_or_default();
                let data_dir = self.data_dir.clone();
                let name = if device_name.trim().is_empty() {
                    keys::default_device_name()
                } else {
                    device_name
                };
                let enable_result = ferryx_foundation::blocking::run_blocking(move || {
                    let state = SyncState::open(&SyncState::default_path(&data_dir))
                        .map_err(IpcError::from)?;
                    let previous = state.config().map_err(IpcError::from)?;
                    let meta = ctx.server.meta().map_err(IpcError::from)?;
                    let owning_account = daemon_meta
                        .sync_account_id
                        .filter(|id| !id.is_empty())
                        .or_else(|| {
                            (!previous.account_id.is_empty()).then(|| previous.account_id.clone())
                        });
                    let mut switched_account = false;
                    if let Some(prev) = owning_account {
                        if prev != meta.account_id {
                            if !adopt_different_account {
                                return Err(IpcError::from(SyncError::AccountChanged));
                            }
                            switched_account = true;
                            state.forget_server().map_err(IpcError::from)?;
                        }
                    }
                    let outcome = keys::enable(&ctx, &name, &origin).map_err(IpcError::from)?;
                    let new_key_id = state.config().map_err(IpcError::from)?.key_id;
                    state.set_last_error(None).map_err(IpcError::from)?;
                    Ok((outcome, meta.account_id, new_key_id, switched_account))
                })
                .await;

                match enable_result {
                    Ok((outcome, account_id, new_key_id, switched_account)) => {
                        if switched_account {
                            let _ = self.registry.clear_daemon_sync_cursor_and_mirror().await;
                            if !new_key_id.is_empty() {
                                let _ = self.registry.sync_key_id_or_reset(&new_key_id).await;
                            }
                        }
                        let _ = self.registry.set_sync_opt_out(false).await;
                        let _ = self.registry.set_sync_account_id(Some(&account_id)).await;
                        let _ = self.registry.set_sync_enabled(true).await;
                        {
                            let mut rt = self.runtime_state.lock();
                            rt.previous_account_id = None;
                            rt.consecutive_failures = 0;
                            rt.lifecycle = match &outcome {
                                EnableOutcome::Created { .. } | EnableOutcome::Joined => {
                                    BrowserSyncLifecycleState::Synced
                                }
                                EnableOutcome::NeedsKey => BrowserSyncLifecycleState::NeedsKey,
                            };
                        }
                        drop(cycle);
                        self.immediate_wake.notify_one();
                        match outcome {
                            EnableOutcome::Created { recovery_secret } => {
                                if show_secret {
                                    Ok(json!({
                                        "outcome": "created",
                                        "recoverySecret": recovery_secret,
                                    }))
                                } else {
                                    // Never leak the recovery secret when `show_secret` was not requested.
                                    Ok(json!({
                                        "outcome": "created",
                                        "recoverySecretRedacted": true,
                                    }))
                                }
                            }
                            EnableOutcome::Joined => Ok(json!({ "outcome": "joined" })),
                            EnableOutcome::NeedsKey => Ok(json!({ "outcome": "needsKey" })),
                        }
                    }
                    Err(error) => {
                        if error.code
                            == IpcErrorCode::Custom(SyncError::AccountChanged.code().into())
                        {
                            self.runtime_state.lock().lifecycle =
                                BrowserSyncLifecycleState::AccountMismatch;
                        }
                        Err(error)
                    }
                }
            }
            BrowserSyncOp::Disable { delete_server_data } => {
                let cycle = self.cycle_mutex.lock().await;
                // Persist opt-out FIRST so daemon restarts never auto-rejoin.
                self.registry
                    .set_sync_opt_out(true)
                    .await
                    .map_err(|error| IpcError::internal(error.to_string()))?;
                self.registry
                    .set_sync_enabled(false)
                    .await
                    .map_err(|error| IpcError::internal(error.to_string()))?;

                let ctx_result = self.build_context();
                let data_dir = self.data_dir.clone();
                let key_slot_factory = Arc::clone(&self.providers.key_slot_factory);
                ferryx_foundation::blocking::run_blocking(move || match ctx_result {
                    Ok((ctx, _)) => match keys::disable(&ctx, delete_server_data) {
                        Ok(()) => Ok(()),
                        Err(error)
                            if !delete_server_data
                                && (error.is_transient() || error == SyncError::NotSignedIn) =>
                        {
                            disable_locally(&data_dir, &key_slot_factory).map_err(IpcError::from)
                        }
                        Err(error) => Err(IpcError::from(error)),
                    },
                    Err(SyncError::NotSignedIn) if !delete_server_data => {
                        disable_locally(&data_dir, &key_slot_factory).map_err(IpcError::from)
                    }
                    Err(error) => Err(IpcError::from(error)),
                })
                .await?;

                let _ = self.registry.clear_daemon_sync_cursor_and_mirror().await;
                {
                    let mut rt = self.runtime_state.lock();
                    rt.lifecycle = BrowserSyncLifecycleState::Disabled;
                    rt.consecutive_failures = 0;
                }
                drop(cycle);
                self.immediate_wake.notify_one();
                Ok(Value::Null)
            }
            BrowserSyncOp::Recover { secret } => {
                if self.should_pause().await {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                        "browser sync is paused while an older desktop app is running",
                    ));
                }
                let cycle = self.cycle_mutex.lock().await;
                let (ctx, origin) = self.build_context().map_err(IpcError::from)?;
                let data_dir = self.data_dir.clone();
                let account_id = ferryx_foundation::blocking::run_blocking(move || {
                    let state = SyncState::open(&SyncState::default_path(&data_dir))
                        .map_err(IpcError::from)?;
                    let config = state.config().map_err(IpcError::from)?;
                    let meta = ctx.server.meta().map_err(IpcError::from)?;
                    if !config.enabled {
                        // Validate the recovery secret before enabling so a typo leaves config
                        // and opt-out state untouched.
                        let parsed =
                            crate::browser::sync::crypto::SyncKey::from_recovery_secret(&secret)
                                .map_err(|_| IpcError::from(SyncError::InvalidRecoverySecret))?;
                        if meta.key_id.as_deref() != Some(parsed.key_id().as_str()) {
                            return Err(IpcError::from(SyncError::RecoveryMismatch));
                        }
                        // Allow `ferryx-cli browser sync recover <secret>` directly from `needsKey`.
                        let device_id = if !config.device_id.is_empty() {
                            config.device_id.clone()
                        } else {
                            ctx.broker
                                .device_id()
                                .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
                        };
                        let device_name = if !config.device_name.is_empty() {
                            config.device_name.clone()
                        } else {
                            keys::default_device_name()
                        };
                        state
                            .set_config(&SyncConfig {
                                enabled: true,
                                account_id: meta.account_id.clone(),
                                account_origin: origin,
                                key_id: meta.key_id.clone().unwrap_or_default(),
                                cursor: config.cursor,
                                device_id: device_id.clone(),
                                device_name: device_name.clone(),
                                last_sync_at: config.last_sync_at,
                            })
                            .map_err(IpcError::from)?;
                        ctx.server
                            .put_device(&device_id, &device_name)
                            .map_err(IpcError::from)?;
                    }
                    keys::recover(&ctx, &secret).map_err(IpcError::from)?;
                    state.set_last_error(None).map_err(IpcError::from)?;
                    Ok(meta.account_id)
                })
                .await?;
                let _ = self.registry.set_sync_opt_out(false).await;
                let _ = self.registry.set_sync_account_id(Some(&account_id)).await;
                let _ = self.registry.set_sync_enabled(true).await;
                self.runtime_state.lock().lifecycle = BrowserSyncLifecycleState::Synced;
                drop(cycle);
                self.immediate_wake.notify_one();
                Ok(Value::Null)
            }
            BrowserSyncOp::ResetKey => {
                if self.should_pause().await {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                        "browser sync is paused while an older desktop app is running",
                    ));
                }
                let cycle = self.cycle_mutex.lock().await;
                let (ctx, _) = self.build_context().map_err(IpcError::from)?;
                let secret = ferryx_foundation::blocking::run_blocking(move || {
                    keys::reset_key(&ctx).map_err(IpcError::from)
                })
                .await?;
                drop(cycle);
                self.immediate_wake.notify_one();
                Ok(Value::String(secret))
            }
            BrowserSyncOp::RecoverySecret => {
                let _cycle = self.cycle_mutex.lock().await;
                let (ctx, _) = self.build_context().map_err(IpcError::from)?;
                let secret = ferryx_foundation::blocking::run_blocking(move || {
                    keys::recovery_secret(&ctx).map_err(IpcError::from)
                })
                .await?;
                Ok(Value::String(secret))
            }
            BrowserSyncOp::Now => {
                let report = self.sync_now().await?;
                serde_json::to_value(report).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserSyncOp::RemoveDevice { device_id } => {
                if self.vault_mailbox.is_some() {
                    let outcome = self.remove_machine(&device_id, false).await?;
                    serde_json::to_value(outcome).map_err(|e| IpcError::internal(e.to_string()))
                } else {
                    let _cycle = self.cycle_mutex.lock().await;
                    let (ctx, _) = self.build_context().map_err(IpcError::from)?;
                    let target_device_id = device_id.clone();
                    ferryx_foundation::blocking::run_blocking(move || {
                        ctx.server.delete_device(&device_id).map_err(IpcError::from)
                    })
                    .await?;
                    use ferryx_browser_host::vault_account_mailbox::{
                        RemovalRotationStep, REMOVE_MACHINE_CONFIRM_TEXT,
                    };
                    let outcome = UnifiedRemovalOutcome {
                        target_device_id,
                        step: RemovalRotationStep::Done,
                        locally_revoked: true,
                        rotation_pending: false,
                        recovery_secret_changed: false,
                        new_recovery_secret: None,
                        confirm_text: REMOVE_MACHINE_CONFIRM_TEXT.to_owned(),
                        rotated_items: Vec::new(),
                        revoked_principals: Vec::new(),
                        last_error: None,
                    };
                    serde_json::to_value(outcome).map_err(|e| IpcError::internal(e.to_string()))
                }
            }
            BrowserSyncOp::SetVaultAccountSync { enabled } => {
                let deleted = self.set_vault_account_sync(enabled).await?;
                Ok(json!({
                    "accountSyncEnabled": enabled,
                    "deletedRecords": deleted,
                }))
            }
            BrowserSyncOp::VaultAccountSyncStatus => {
                let report = self.vault_account_sync_status().await?;
                serde_json::to_value(report).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserSyncOp::PublishTabs { spaces } => {
                if self.should_pause().await {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                        "browser sync is paused while an older desktop app is running",
                    ));
                }
                let spaces: Vec<TabSpace> = serde_json::from_value(spaces).map_err(|error| {
                    IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        format!("invalid spaces payload: {error}"),
                    )
                })?;
                let data_dir = self.data_dir.clone();
                let changed = ferryx_foundation::blocking::run_blocking(move || {
                    let state = SyncState::open(&SyncState::default_path(&data_dir))
                        .map_err(IpcError::from)?;
                    let config = state.config().map_err(IpcError::from)?;
                    if !config.enabled {
                        return Ok(false);
                    }
                    state
                        .publish_own_tabs(&TabsRecord {
                            device_id: config.device_id,
                            device_name: config.device_name,
                            updated_at: now_ms(),
                            spaces: sanitize_spaces(spaces),
                            deleted: false,
                        })
                        .map_err(IpcError::from)
                })
                .await?;
                if changed {
                    self.notify_local_change();
                }
                Ok(Value::Null)
            }
            BrowserSyncOp::PublishSettings { values, defaults } => {
                if self.should_pause().await {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                        "browser sync is paused while an older desktop app is running",
                    ));
                }
                let data_dir = self.data_dir.clone();
                let (changed, synced) = ferryx_foundation::blocking::run_blocking(move || {
                    let state = SyncState::open(&SyncState::default_path(&data_dir))
                        .map_err(IpcError::from)?;
                    if !state.config().map_err(IpcError::from)?.enabled {
                        return Ok((false, serde_json::Map::new()));
                    }
                    let changed = state
                        .publish_settings(&values, &defaults, now_ms())
                        .map_err(IpcError::from)?;
                    let synced = state.settings_object().map_err(IpcError::from)?;
                    Ok((changed, synced))
                })
                .await?;
                if changed {
                    self.notify_local_change();
                }
                Ok(Value::Object(synced))
            }
            BrowserSyncOp::RemoteTabs => {
                let data_dir = self.data_dir.clone();
                let tabs = ferryx_foundation::blocking::run_blocking(move || {
                    let state = SyncState::open(&SyncState::default_path(&data_dir))
                        .map_err(IpcError::from)?;
                    if !state.config().map_err(IpcError::from)?.enabled {
                        return Ok(Vec::new());
                    }
                    state.remote_tabs().map_err(IpcError::from)
                })
                .await?;
                serde_json::to_value(tabs).map_err(|e| IpcError::internal(e.to_string()))
            }
        }
    }

    /// Dispatches one `DaemonRequest::BrowserLibraryCall { op }`, covering all 15 desktop
    /// `BrowserLibrary` commands plus history visit/title recording and reload.
    pub async fn handle_library_op(&self, op: BrowserLibraryOp) -> Result<Value, IpcError> {
        if self.should_pause().await {
            return Err(IpcError::new(
                IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into()),
                "browser library is paused while an older desktop app is running",
            ));
        }
        match op {
            BrowserLibraryOp::BookmarksGet => {
                let library = Arc::clone(&self.library);
                let view =
                    ferryx_foundation::blocking::run_blocking(move || bookmarks_view(&library))
                        .await?;
                serde_json::to_value(view).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarkAdd {
                title,
                url,
                parent_id,
            } => {
                let parent = parent_id.unwrap_or_else(|| BAR_ROOT.to_string());
                let (bookmark, _): (Bookmark, _) = self
                    .mutate_bookmarks(move |store| store.add_bookmark(&title, &url, &parent))
                    .await?;
                serde_json::to_value(bookmark).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarkFolderCreate { name, parent_id } => {
                let parent = parent_id.unwrap_or_else(|| BAR_ROOT.to_string());
                let (folder, _): (BookmarkFolder, _) = self
                    .mutate_bookmarks(move |store| store.create_folder(&name, &parent))
                    .await?;
                serde_json::to_value(folder).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarkUpdate { id, title, url } => {
                let (_, view) = self
                    .mutate_bookmarks(move |store| {
                        store.update(&id, title.as_deref(), url.as_deref())
                    })
                    .await?;
                serde_json::to_value(view).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarkMove {
                id,
                parent_id,
                index,
            } => {
                let (_, view) = self
                    .mutate_bookmarks(move |store| store.move_item(&id, &parent_id, index))
                    .await?;
                serde_json::to_value(view).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarkDelete { id } => {
                let (_, view) = self
                    .mutate_bookmarks(move |store| store.delete(&id))
                    .await?;
                serde_json::to_value(view).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::BookmarksImport { root, entries } => {
                let entries: Vec<ImportedBookmark> =
                    serde_json::from_value(entries).map_err(|error| {
                        IpcError::new(
                            IpcErrorCode::InvalidArgument,
                            format!("invalid bookmark import entries: {error}"),
                        )
                    })?;
                let (count, _) = self
                    .mutate_bookmarks(move |store| store.import(&root, &entries))
                    .await?;
                serde_json::to_value(count).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistoryList {
                query,
                before,
                limit,
            } => {
                let library = Arc::clone(&self.library);
                let entries: Vec<HistoryEntry> =
                    ferryx_foundation::blocking::run_blocking(move || {
                        Ok(library.with_history(|history| {
                            history.list(
                                query.as_deref().unwrap_or(""),
                                before,
                                limit.unwrap_or(200),
                            )
                        })?)
                    })
                    .await?;
                serde_json::to_value(entries).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistorySuggest { query, limit } => {
                let library = Arc::clone(&self.library);
                let entries: Vec<HistoryEntry> =
                    ferryx_foundation::blocking::run_blocking(move || {
                        Ok(library
                            .with_history(|history| history.suggest(&query, limit.unwrap_or(8)))?)
                    })
                    .await?;
                serde_json::to_value(entries).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistoryDelete { url } => {
                let library = Arc::clone(&self.library);
                let removed = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(library.with_history(|history| history.delete_url(&url))?)
                })
                .await?;
                self.notify_library_changed("history");
                serde_json::to_value(removed).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistoryClear { from, to } => {
                let library = Arc::clone(&self.library);
                ferryx_foundation::blocking::run_blocking(move || {
                    library.with_history(|history| match (from, to) {
                        (None, None) => history.clear_all(),
                        (from, to) => history
                            .clear_range(from.unwrap_or(0), to.unwrap_or(i64::MAX))
                            .map(|_| ()),
                    })?;
                    Ok(())
                })
                .await?;
                self.notify_library_changed("history");
                Ok(Value::Null)
            }
            BrowserLibraryOp::HistoryImport { visits } => {
                let visits: Vec<ImportedVisit> =
                    serde_json::from_value(visits).map_err(|error| {
                        IpcError::new(
                            IpcErrorCode::InvalidArgument,
                            format!("invalid history import visits: {error}"),
                        )
                    })?;
                let library = Arc::clone(&self.library);
                let inserted = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(library.with_history(|history| history.import(&visits))?)
                })
                .await?;
                self.notify_library_changed("history");
                serde_json::to_value(inserted).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistoryMigrateLegacy { visits } => {
                let visits: Vec<ImportedVisit> =
                    serde_json::from_value(visits).map_err(|error| {
                        IpcError::new(
                            IpcErrorCode::InvalidArgument,
                            format!("invalid legacy history visits: {error}"),
                        )
                    })?;
                let library = Arc::clone(&self.library);
                let result = ferryx_foundation::blocking::run_blocking(move || {
                    let imported = library.with_history(|history| {
                        history.import_once(LEGACY_MIGRATION_KEY, &now_ms().to_string(), &visits)
                    })?;
                    Ok(match imported {
                        Some(imported) => DaemonLegacyMigration {
                            imported,
                            already_migrated: false,
                        },
                        None => DaemonLegacyMigration {
                            imported: 0,
                            already_migrated: true,
                        },
                    })
                })
                .await?;
                if result.imported > 0 {
                    self.notify_library_changed("history");
                }
                serde_json::to_value(result).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::HistorySetEnabled { enabled } => {
                self.history_recorder.set_enabled(enabled);
                Ok(Value::Null)
            }
            BrowserLibraryOp::HistoryRecordVisit {
                url,
                title,
                visited_at,
            } => {
                if !self.history_recorder.enabled() {
                    return Ok(Value::Null);
                }
                let library = Arc::clone(&self.library);
                ferryx_foundation::blocking::run_blocking(move || {
                    library.with_history(|history| {
                        history
                            .record_visit(&url, title.as_deref(), visited_at, false)
                            .map(|_| ())
                    })?;
                    Ok(())
                })
                .await?;
                self.notify_library_changed("history");
                Ok(Value::Null)
            }
            BrowserLibraryOp::HistoryUpdateTitle { url, title } => {
                if !self.history_recorder.enabled() {
                    return Ok(Value::Null);
                }
                let library = Arc::clone(&self.library);
                ferryx_foundation::blocking::run_blocking(move || {
                    library.with_history(|history| history.update_title(&url, &title))?;
                    Ok(())
                })
                .await?;
                self.notify_library_changed("history");
                Ok(Value::Null)
            }
            BrowserLibraryOp::SearchSuggest { engine, query } => {
                let suggestions = self.search_suggest(&engine, &query).await?;
                serde_json::to_value(suggestions).map_err(|e| IpcError::internal(e.to_string()))
            }
            BrowserLibraryOp::Reload => {
                self.library.close();
                self.notify_library_changed("bookmarks");
                self.notify_library_changed("history");
                Ok(Value::Null)
            }
        }
    }

    async fn mutate_bookmarks<T, F>(&self, change: F) -> Result<(T, DaemonBookmarksView), IpcError>
    where
        T: Send + 'static,
        F: FnOnce(
                &mut crate::browser::library::bookmarks::BookmarkStore,
            ) -> Result<T, BookmarkError>
            + Send
            + 'static,
    {
        let library = Arc::clone(&self.library);
        let result = ferryx_foundation::blocking::run_blocking(move || {
            let value = library.with_bookmarks(|store| {
                let value = change(store)?;
                store.save()?;
                Ok(value)
            })?;
            Ok((value, bookmarks_view(&library)?))
        })
        .await?;
        self.notify_library_changed("bookmarks");
        Ok(result)
    }

    fn suggest_http_client(&self) -> Result<&reqwest::Client, IpcError> {
        self.suggest_http_client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .user_agent(concat!("Ferryx/", env!("CARGO_PKG_VERSION")))
                    .timeout(Duration::from_millis(1500))
                    .build()
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| IpcError::internal(error.clone()))
    }

    async fn search_suggest(&self, engine: &str, query: &str) -> Result<Vec<String>, IpcError> {
        let unavailable = |message: String| IpcError::new(IpcErrorCode::HostUnavailable, message);
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let url = suggest::suggest_url(engine, query).ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("unknown search engine: {engine}"),
            )
        })?;
        let client = self.suggest_http_client()?;
        let response = client
            .get(url)
            .send()
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        if !response.status().is_success() {
            return Err(unavailable(format!(
                "suggest endpoint answered {}",
                response.status()
            )));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        suggest::parse_open_search(&body, 6)
            .ok_or_else(|| unavailable("suggest endpoint sent an unexpected body".into()))
    }

    fn emit_event(&self, event: &str, payload: Value) {
        let _ = self.remote_event_tx.send(DaemonRemoteEvent {
            event: event.to_owned(),
            payload,
        });
    }

    fn notify_library_changed(&self, kind: &str) {
        self.emit_event(
            DAEMON_EVENT_BROWSER_LIBRARY_CHANGED,
            json!({ "kind": kind }),
        );
        self.notify_local_change();
    }

    fn announce_report(&self, report: &SyncReport) {
        if report.bookmarks_changed {
            self.emit_event(
                DAEMON_EVENT_BROWSER_LIBRARY_CHANGED,
                json!({ "kind": "bookmarks" }),
            );
        }
        if report.history_changed {
            self.emit_event(
                DAEMON_EVENT_BROWSER_LIBRARY_CHANGED,
                json!({ "kind": "history" }),
            );
        }
        self.emit_event(
            DAEMON_EVENT_BROWSER_SYNC_CHANGED,
            json!({ "report": report }),
        );
    }
}

enum CycleOutcome {
    Synced {
        report: SyncReport,
        server: Arc<dyn SyncServer>,
        cursor: i64,
        long_poll: bool,
        account_id: String,
    },
    Idle {
        lifecycle: BrowserSyncLifecycleState,
        previous_account_id: Option<String>,
    },
}

enum LoopStep {
    Synced {
        server: Arc<dyn SyncServer>,
        cursor: i64,
        long_poll: bool,
    },
    Backoff(Duration),
    IdleWait(Duration),
}

fn run_sync_with_key_follow(ctx: &SyncContext) -> Result<SyncReport, SyncError> {
    match engine::sync_once(ctx) {
        Err(SyncError::KeyChanged) if keys::follow_key_change(ctx)? => engine::sync_once(ctx),
        Err(SyncError::NeedsKey) if keys::try_sealed_copy(ctx)? => engine::sync_once(ctx),
        other => other,
    }
}

fn disable_locally(data_dir: &Path, key_slot_factory: &KeySlotFactory) -> Result<(), SyncError> {
    let state = SyncState::open(&SyncState::default_path(data_dir))?;
    let config = state.config()?;
    if !config.account_id.is_empty() {
        let key_slot = key_slot_factory(&data_dir.join("browser").join("sync"));
        key_slot.delete(&config.account_id)?;
    }
    state.forget_server()?;
    state.set_config(&SyncConfig {
        enabled: false,
        key_id: String::new(),
        ..state.config()?
    })?;
    state.set_last_error(None)
}

fn record_error(state: &SyncState, error: &SyncError) {
    let last = LastError {
        code: error.code().to_string(),
        message: error.to_string(),
        at: now_ms(),
    };
    if let Err(failure) = state.set_last_error(Some(&last)) {
        tracing::warn!(%failure, "could not record the browser sync error");
    }
}

fn bookmarks_view(library: &BrowserLibrary) -> Result<DaemonBookmarksView, IpcError> {
    let tree = library.with_bookmarks(|store| Ok(store.tree().clone()))?;
    let recovery = match library.bookmark_recovery() {
        Some(LoadOutcome::RecoveredFromBackup) => Some("recoveredFromBackup".to_string()),
        Some(LoadOutcome::ResetCorrupt) => Some("resetCorrupt".to_string()),
        _ => None,
    };
    Ok(DaemonBookmarksView { tree, recovery })
}
