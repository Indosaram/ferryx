//! Tauri commands for browser sync, and the legacy fallback background loop that runs ONLY when
//! the connected daemon does not advertise `browserSyncV1`.
//!
//! When talking to a daemon with `browserSyncV1`:
//! * Every sync command forwards directly to the daemon (`DaemonRequest::BrowserSyncCall`).
//! * The daemon owns `<data>/browser/sync.lock`, `BrowserLibrary`, and the long-poll sync loop,
//!   and emits `browser_sync_changed` / `browser_library_changed` over `SubscribeRemoteEvents`.
//! * The desktop app does NOT run a second sync loop.
//!
//! When talking to an older daemon without `browserSyncV1`:
//! * Every command falls back to today's local `SyncState` + `BrowserLibrary`.
//! * The app runs today's background loop while holding `<data>/browser/sync.lock`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::{watch, Notify};

use crate::browser::library::BrowserLibrary;
use crate::browser::sync::keys::{self, EnableOutcome};
use crate::browser::sync::lock::SyncLockFile;
use crate::browser::sync::model::{sanitize_spaces, TabSpace, TabsRecord};
use crate::browser::sync::state::{LastError, SyncState};
use crate::browser::sync::transport::{HttpSyncServer, KeySlot, OsKeySlot, VaultKeyBroker};
use crate::browser::sync::{engine, now_ms, SyncContext, SyncError, SyncReport};
use crate::browser::vault::owner_client::DaemonOwner;
use crate::ipc_browser_library::{library, BROWSER_LIBRARY_CHANGED_EVENT};
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::daemon::protocol::{
    BrowserSyncLifecycleState, BrowserSyncOp, BROWSER_SYNC_CAPABILITY,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_remote_core::browser_sync::SyncMeta;
use ferryx_vault::account_mailbox_state::{
    UnifiedRemovalOutcome, VaultSyncStatusReport, REMOVE_MACHINE_CONFIRM_TEXT,
};

pub const BROWSER_SYNC_CHANGED_EVENT: &str = "browser_sync_changed";

/// Time between cycles while nothing fails (legacy fallback loop only).
const IDLE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Wait after a local change, so a burst of edits syncs as one cycle (legacy fallback loop only).
const CHANGE_DEBOUNCE: Duration = Duration::from_secs(5);
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_secs(2);

static WAKE: OnceLock<Notify> = OnceLock::new();
static CYCLE_LOCK: Mutex<()> = Mutex::new(());
static DAEMON_OWNED: OnceLock<watch::Sender<bool>> = OnceLock::new();

fn wake() -> &'static Notify {
    WAKE.get_or_init(Notify::new)
}

fn daemon_owned_tx() -> &'static watch::Sender<bool> {
    DAEMON_OWNED.get_or_init(|| watch::channel(false).0)
}

/// Pure policy deciding whether the desktop app must run its own sync loop: ONLY when the
/// daemon lacks `browserSyncV1`.
#[must_use]
pub fn should_run_app_sync_loop(daemon_capabilities: &[String]) -> bool {
    !daemon_capabilities
        .iter()
        .any(|cap| cap == BROWSER_SYNC_CAPABILITY)
}

/// Updates whether the connected daemon currently owns browser sync (`browserSyncV1`).
/// Called by the remote-event bridge on connect/reconnect and by `start_sync_loop`.
pub fn set_daemon_browser_sync_active(active: bool) {
    daemon_owned_tx().send_replace(active);
}

/// Whether the connected daemon currently owns browser sync and `BrowserLibrary`.
#[must_use]
pub fn daemon_browser_sync_active() -> bool {
    *daemon_owned_tx().borrow()
}

/// Asks the legacy fallback background loop for a cycle soon (no-op when the daemon owns sync).
pub fn poke() {
    if !daemon_browser_sync_active() {
        wake().notify_one();
    }
}

/// The delay before the next attempt after `failures` transient failures in a row.
fn backoff(failures: u32) -> Duration {
    let factor = 2u32.saturating_pow(failures.saturating_sub(1).min(16));
    FIRST_BACKOFF.saturating_mul(factor).min(MAX_BACKOFF)
}

fn sync_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("browser").join("sync")
}

/// Tries forwarding a browser sync op to the daemon when it supports `browserSyncV1`.
/// Returns `None` when no daemon client is managed or the daemon predates `browserSyncV1`,
/// signalling the caller to run the local fallback path.
async fn try_daemon_sync<R: tauri::Runtime, T: DeserializeOwned>(
    app: &AppHandle<R>,
    op: BrowserSyncOp,
) -> Option<Result<T, IpcError>> {
    let client = crate::hooks::daemon_client(app)?;
    match client.browser_sync_call(op).await {
        Ok(value) => {
            set_daemon_browser_sync_active(true);
            Some(serde_json::from_value(value).map_err(|error| {
                IpcError::internal(format!("unexpected daemon browser sync reply: {error}"))
            }))
        }
        Err(error) if error.code == IpcErrorCode::DaemonUpgradeRequired => {
            set_daemon_browser_sync_active(false);
            None
        }
        Err(error) => Some(Err(error)),
    }
}

/// The parts that need no account session: the stores and the state database (legacy fallback).
struct Local {
    data_dir: PathBuf,
    library: Arc<BrowserLibrary>,
}

impl Local {
    fn of<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Self, IpcError> {
        let library = library(app)?;
        Ok(Self {
            data_dir: library.data_dir().to_path_buf(),
            library,
        })
    }

    fn state(&self) -> Result<SyncState, SyncError> {
        SyncState::open(&SyncState::default_path(&self.data_dir))
    }

    /// A full context, with the server reached through this machine's account session.
    fn context(&self) -> Result<(SyncContext, String), SyncError> {
        let (server, origin) = HttpSyncServer::from_account_session()?;
        let ctx = SyncContext {
            data_dir: self.data_dir.clone(),
            library: Arc::clone(&self.library),
            server: Arc::new(server),
            broker: Arc::new(VaultKeyBroker::new(DaemonOwner::new())),
            key_slot: Arc::new(OsKeySlot::new(&sync_dir(&self.data_dir))),
            shared: None,
        };
        Ok((ctx, origin))
    }
}

/// Runs `operation` on a blocking thread.
async fn blocking<R, T, F>(app: &AppHandle<R>, operation: F) -> Result<T, IpcError>
where
    R: tauri::Runtime,
    T: Send + 'static,
    F: FnOnce(&Local) -> Result<T, SyncError> + Send + 'static,
{
    let local = Local::of(app)?;
    ferryx_foundation::blocking::run_blocking(move || operation(&local).map_err(IpcError::from))
        .await
}

/// Runs `operation` on a blocking thread with the cycle lock held.
async fn locked<R, T, F>(app: &AppHandle<R>, operation: F) -> Result<T, IpcError>
where
    R: tauri::Runtime,
    T: Send + 'static,
    F: FnOnce(&Local) -> Result<T, SyncError> + Send + 'static,
{
    blocking(app, move |local| {
        let _cycle = CYCLE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        operation(local)
    })
    .await
}

/// One cycle, following a key change or a newly sealed key copy before giving up.
fn cycle(ctx: &SyncContext) -> Result<SyncReport, SyncError> {
    match engine::sync_once(ctx) {
        Err(SyncError::KeyChanged) if keys::follow_key_change(ctx)? => engine::sync_once(ctx),
        Err(SyncError::NeedsKey) if keys::try_sealed_copy(ctx)? => engine::sync_once(ctx),
        other => other,
    }
}

/// Tracks whether THIS process's legacy fallback loop currently holds `<data>/browser/sync.lock`.
/// `cmd_browser_sync_now` runs inside the in-process `SYNC_LOCK` mutex, so when the legacy loop
/// already holds the OS file lock for this process it must NOT open a second handle and fail
/// `SyncLockFile::try_acquire` against itself.
static LEGACY_LOOP_HOLDS_SYNC_LOCK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct LegacyLoopSyncLockGuard(Option<SyncLockFile>);

impl LegacyLoopSyncLockGuard {
    fn new(lock: SyncLockFile) -> Self {
        let _cycle = CYCLE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        LEGACY_LOOP_HOLDS_SYNC_LOCK.store(true, std::sync::atomic::Ordering::Release);
        Self(Some(lock))
    }
}

impl Drop for LegacyLoopSyncLockGuard {
    fn drop(&mut self) {
        // Hold `CYCLE_LOCK` while clearing the flag and dropping the OS `SyncLockFile` so a
        // concurrent `cmd_browser_sync_now -> run_cycle` can never remain inside `cycle(&ctx)`
        // after `sync.lock` has been handed back to the daemon.
        let _cycle = CYCLE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        LEGACY_LOOP_HOLDS_SYNC_LOCK.store(false, std::sync::atomic::Ordering::Release);
        let _ = self.0.take();
    }
}

/// Runs a cycle when sync is on and records its failure. `Ok(None)`: sync is off, another
/// process holds `<data>/browser/sync.lock`, or this machine is not signed in.
fn run_cycle(local: &Local) -> Result<Option<SyncReport>, SyncError> {
    let state = local.state()?;
    if !state.config()?.enabled {
        return Ok(None);
    }
    let _sync_lock = if LEGACY_LOOP_HOLDS_SYNC_LOCK.load(std::sync::atomic::Ordering::Acquire) {
        None
    } else {
        match SyncLockFile::try_acquire(&local.data_dir)? {
            Some(lock) => Some(lock),
            None => return Ok(None),
        }
    };
    let ctx = match local.context() {
        Ok((ctx, _)) => ctx,
        Err(SyncError::NotSignedIn) => {
            record_error(&state, &SyncError::NotSignedIn);
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    cycle(&ctx).map(Some).inspect_err(|error| {
        if *error != SyncError::Disabled {
            record_error(&state, error);
        }
    })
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

fn announce<R: tauri::Runtime>(app: &AppHandle<R>, outcome: &Result<Option<SyncReport>, IpcError>) {
    match outcome {
        Ok(Some(report)) => {
            if report.bookmarks_changed {
                let _ = app.emit(
                    BROWSER_LIBRARY_CHANGED_EVENT,
                    json!({ "kind": "bookmarks" }),
                );
            }
            if report.history_changed {
                let _ = app.emit(BROWSER_LIBRARY_CHANGED_EVENT, json!({ "kind": "history" }));
            }
            let _ = app.emit(BROWSER_SYNC_CHANGED_EVENT, json!({ "report": report }));
        }
        Ok(None) => {}
        Err(error) => {
            let _ = app.emit(BROWSER_SYNC_CHANGED_EVENT, json!({ "error": error }));
        }
    }
}

/// Probes `daemon_client` for `browserSyncV1` and runs the legacy app sync loop ONLY when the
/// daemon lacks `browserSyncV1`. Holds `<data>/browser/sync.lock` around the legacy loop and
/// releases it immediately if a newer daemon with `browserSyncV1` takes over.
pub fn start_sync_loop<R: tauri::Runtime, L: DaemonLifecycle + 'static>(
    app: AppHandle<R>,
    daemon_client: Arc<DaemonClient<L>>,
) {
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        let mut daemon_owned_rx = daemon_owned_tx().subscribe();
        let initial_daemon_owned = daemon_client.has_browser_sync().await.unwrap_or(false);
        set_daemon_browser_sync_active(initial_daemon_owned);

        let mut failures = 0u32;
        loop {
            if *daemon_owned_rx.borrow() {
                // Daemon owns browser sync (`browserSyncV1`): stay completely dormant until
                // capabilities change (e.g. rollback to an older daemon without `browserSyncV1`).
                if daemon_owned_rx.changed().await.is_err() {
                    break;
                }
                continue;
            }

            // Hold `<data>/browser/sync.lock` around the active legacy fallback loop.
            let Ok(data_dir) = library(&app).map(|lib| lib.data_dir().to_path_buf()) else {
                tokio::select! {
                    changed = daemon_owned_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(LOCK_RETRY_INTERVAL) => {}
                }
                continue;
            };
            let lock_dir = data_dir.clone();
            let lock = ferryx_foundation::blocking::run_blocking(move || {
                SyncLockFile::try_acquire(&lock_dir).map_err(IpcError::from)
            })
            .await;
            let Ok(Some(raw_loop_lock)) = lock else {
                tokio::select! {
                    changed = daemon_owned_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(LOCK_RETRY_INTERVAL) => {}
                }
                continue;
            };
            let loop_lock = ferryx_foundation::blocking::run_blocking(move || {
                Ok::<_, IpcError>(LegacyLoopSyncLockGuard::new(raw_loop_lock))
            })
            .await
            .ok();
            let Some(loop_lock) = loop_lock else {
                continue;
            };

            // Inner legacy loop while holding `sync.lock`; breaks immediately if daemon acquires
            // `browserSyncV1`, dropping `loop_lock` under `CYCLE_LOCK` before the daemon takes over.
            while !*daemon_owned_rx.borrow() {
                let outcome = locked(&app, |local| {
                    let state = local.state()?;
                    if !state.config()?.enabled {
                        return Ok(None);
                    }
                    let ctx = match local.context() {
                        Ok((ctx, _)) => ctx,
                        Err(SyncError::NotSignedIn) => {
                            record_error(&state, &SyncError::NotSignedIn);
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    };
                    cycle(&ctx).map(Some).inspect_err(|error| {
                        if *error != SyncError::Disabled {
                            record_error(&state, error);
                        }
                    })
                })
                .await;
                announce(&app, &outcome);
                let delay = match &outcome {
                    Err(error)
                        if error.details.as_ref().and_then(|d| d.get("transient"))
                            == Some(&Value::Bool(true)) =>
                    {
                        failures += 1;
                        backoff(failures)
                    }
                    _ => {
                        failures = 0;
                        IDLE_INTERVAL
                    }
                };
                tokio::select! {
                    changed = daemon_owned_rx.changed() => {
                        if changed.is_err() || *daemon_owned_rx.borrow() {
                            break;
                        }
                    }
                    () = wake().notified() => {
                        let wait = if failures > 0 { delay } else { CHANGE_DEBOUNCE };
                        tokio::select! {
                            changed = daemon_owned_rx.changed() => {
                                if changed.is_err() || *daemon_owned_rx.borrow() {
                                    break;
                                }
                            }
                            () = tokio::time::sleep(wait) => {}
                        }
                    }
                    () = tokio::time::sleep(delay) => {}
                }
            }
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                drop(loop_lock);
                Ok::<_, IpcError>(())
            })
            .await;
        }
    }));
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatusView {
    pub signed_in: bool,
    pub enabled: bool,
    pub has_key: bool,
    pub account_id: String,
    pub device_id: String,
    pub device_name: String,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<LastError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<BrowserSyncLifecycleState>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opted_out: bool,
    #[serde(default)]
    pub paused_by_old_app: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_account_id: Option<String>,
    #[serde(default)]
    pub vault_account_sync_enabled: bool,
    #[serde(default)]
    pub vault_rotation_pending: bool,
}

pub async fn cmd_browser_sync_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncStatusView, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::Status).await {
        return result;
    }
    blocking(&app, |local| {
        let state = local.state()?;
        let config = state.config()?;
        let has_key = config.enabled
            && !config.account_id.is_empty()
            && OsKeySlot::new(&sync_dir(&local.data_dir))
                .load(&config.account_id)?
                .is_some_and(|key| key.key_id() == config.key_id);
        Ok(SyncStatusView {
            signed_in: ferryx_remote_core::enroll_client::load_account_session().is_some(),
            enabled: config.enabled,
            has_key,
            account_id: config.account_id,
            device_id: config.device_id,
            device_name: config.device_name,
            last_sync_at: config.last_sync_at,
            last_error: state.last_error()?,
            state: None,
            opted_out: false,
            paused_by_old_app: false,
            previous_account_id: None,
            vault_account_sync_enabled: false,
            vault_rotation_pending: false,
        })
    })
    .await
}

/// The account's sync devices, key id and storage use, from the server.
pub async fn cmd_browser_sync_devices<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncMeta, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::Devices).await {
        return result;
    }
    locked(&app, |local| local.context()?.0.server.meta()).await
}

pub async fn cmd_browser_sync_enable<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_name: String,
    adopt_different_account: Option<bool>,
) -> Result<EnableOutcome, IpcError> {
    let adopt = adopt_different_account.unwrap_or(false);
    if let Some(result) = try_daemon_sync(
        &app,
        BrowserSyncOp::Enable {
            device_name: device_name.clone(),
            show_secret: true,
            adopt_different_account: adopt,
        },
    )
    .await
    {
        return result;
    }
    let outcome = locked(&app, move |local| {
        let (ctx, origin) = local.context()?;
        if adopt {
            local.state()?.forget_server()?;
        }
        let outcome = keys::enable(&ctx, &device_name, &origin)?;
        local.state()?.set_last_error(None)?;
        Ok(outcome)
    })
    .await?;
    poke();
    Ok(outcome)
}

pub async fn cmd_browser_sync_disable<R: tauri::Runtime>(
    app: AppHandle<R>,
    delete_server_data: bool,
) -> Result<(), IpcError> {
    if let Some(result) =
        try_daemon_sync::<_, Value>(&app, BrowserSyncOp::Disable { delete_server_data }).await
    {
        return result.map(|_| ());
    }
    locked(&app, move |local| {
        keys::disable(&local.context()?.0, delete_server_data)
    })
    .await
}

pub async fn cmd_browser_sync_recover<R: tauri::Runtime>(
    app: AppHandle<R>,
    secret: String,
) -> Result<(), IpcError> {
    if let Some(result) = try_daemon_sync::<_, Value>(
        &app,
        BrowserSyncOp::Recover {
            secret: secret.clone(),
        },
    )
    .await
    {
        return result.map(|_| ());
    }
    locked(&app, move |local| {
        keys::recover(&local.context()?.0, &secret)
    })
    .await?;
    poke();
    Ok(())
}

/// Replaces the account's key; answers the new recovery secret.
pub async fn cmd_browser_sync_reset_key<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::ResetKey).await {
        return result;
    }
    let secret = locked(&app, |local| keys::reset_key(&local.context()?.0)).await?;
    poke();
    Ok(secret)
}

pub async fn cmd_browser_sync_recovery_secret<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::RecoverySecret).await {
        return result;
    }
    locked(&app, |local| keys::recovery_secret(&local.context()?.0)).await
}

/// Runs a cycle now and answers what it did.
pub async fn cmd_browser_sync_now<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Option<SyncReport>, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::Now).await {
        return result;
    }
    let outcome = locked(&app, run_cycle).await;
    announce(&app, &outcome);
    outcome
}

pub async fn cmd_browser_sync_remove_device<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_id: String,
) -> Result<(), IpcError> {
    if let Some(result) = try_daemon_sync::<_, Value>(
        &app,
        BrowserSyncOp::RemoveDevice {
            device_id: device_id.clone(),
        },
    )
    .await
    {
        return result.map(|_| ());
    }
    locked(&app, move |local| {
        local.context()?.0.server.delete_device(&device_id)
    })
    .await
}

/// Returns the confirmation warning shown before removing a synced machine across browser & vault
/// (explicitly noting that un-uploaded edits on the removed machine will be lost and the recovery
/// secret will change).
#[tauri::command]
pub fn cmd_browser_sync_remove_machine_confirm_text() -> String {
    REMOVE_MACHINE_CONFIRM_TEXT.to_owned()
}

/// Removes a synced machine across BOTH browser sync and vault in one resumable action, returning
/// whether key rotation is pending (`rotationPending`) and whether the recovery secret changed.
#[tauri::command]
pub async fn cmd_browser_sync_remove_machine<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_id: String,
) -> Result<UnifiedRemovalOutcome, IpcError> {
    if let Some(result) = try_daemon_sync(
        &app,
        BrowserSyncOp::RemoveDevice {
            device_id: device_id.clone(),
        },
    )
    .await
    {
        return result;
    }
    Err(IpcError::new(
        IpcErrorCode::DaemonUpgradeRequired,
        "unified machine removal requires a daemon supporting browserSyncV1",
    ))
}

/// Enables or disables `vault.accountSync`. Turning it off deletes the server's `vault`
/// collection and clears local `vault` mirror entries.
#[tauri::command]
pub async fn cmd_browser_sync_set_vault_account_sync<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
) -> Result<Value, IpcError> {
    if let Some(result) =
        try_daemon_sync(&app, BrowserSyncOp::SetVaultAccountSync { enabled }).await
    {
        return result;
    }
    Err(IpcError::new(
        IpcErrorCode::DaemonUpgradeRequired,
        "vault.accountSync requires a daemon supporting browserSyncV1",
    ))
}

/// Returns per-device vault sync status (`lastSync`, `route`, `pendingCount`,
/// `accountSyncEnabled`, `rotationPending`).
#[tauri::command]
pub async fn cmd_browser_sync_vault_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<VaultSyncStatusReport, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::VaultAccountSyncStatus).await {
        return result;
    }
    Err(IpcError::new(
        IpcErrorCode::DaemonUpgradeRequired,
        "vault account sync status requires a daemon supporting browserSyncV1",
    ))
}

/// Publishes this device's open Spaces and tabs. Ignored while sync is off.
pub async fn cmd_browser_sync_publish_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
    spaces: Vec<TabSpace>,
) -> Result<(), IpcError> {
    let serialized =
        serde_json::to_value(&spaces).map_err(|error| IpcError::internal(error.to_string()))?;
    if let Some(result) =
        try_daemon_sync::<_, Value>(&app, BrowserSyncOp::PublishTabs { spaces: serialized }).await
    {
        return result.map(|_| ());
    }
    let changed = blocking(&app, move |local| {
        let state = local.state()?;
        let config = state.config()?;
        if !config.enabled {
            return Ok(false);
        }
        state.publish_own_tabs(&TabsRecord {
            device_id: config.device_id,
            device_name: config.device_name,
            updated_at: now_ms(),
            spaces: sanitize_spaces(spaces),
            deleted: false,
        })
    })
    .await?;
    if changed {
        poke();
    }
    Ok(())
}

/// Records the UI's current browser settings and answers the synced values to apply.
pub async fn cmd_browser_sync_publish_settings<R: tauri::Runtime>(
    app: AppHandle<R>,
    values: Map<String, Value>,
    defaults: Map<String, Value>,
) -> Result<Map<String, Value>, IpcError> {
    if let Some(result) = try_daemon_sync(
        &app,
        BrowserSyncOp::PublishSettings {
            values: values.clone(),
            defaults: defaults.clone(),
        },
    )
    .await
    {
        return result;
    }
    let (changed, synced) = blocking(&app, move |local| {
        let state = local.state()?;
        if !state.config()?.enabled {
            return Ok((false, Map::new()));
        }
        let changed = state.publish_settings(&values, &defaults, now_ms())?;
        Ok((changed, state.settings_object()?))
    })
    .await?;
    if changed {
        poke();
    }
    Ok(synced)
}

/// Other devices' open Spaces and tabs.
pub async fn cmd_browser_sync_remote_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<TabsRecord>, IpcError> {
    if let Some(result) = try_daemon_sync(&app, BrowserSyncOp::RemoteTabs).await {
        return result;
    }
    blocking(&app, |local| {
        let state = local.state()?;
        if !state.config()?.enabled {
            return Ok(Vec::new());
        }
        state.remote_tabs()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_foundation::ipc_error::IpcErrorCode;

    #[test]
    fn backoff_doubles_from_thirty_seconds_and_caps_at_thirty_minutes() {
        assert_eq!(backoff(1), Duration::from_secs(30));
        assert_eq!(backoff(2), Duration::from_secs(60));
        assert_eq!(backoff(4), Duration::from_secs(240));
        assert_eq!(backoff(7), MAX_BACKOFF);
        assert_eq!(backoff(1_000), MAX_BACKOFF);
    }

    #[test]
    fn sync_errors_cross_ipc_with_their_structured_code() {
        let error = IpcError::from(SyncError::NeedsKey);
        assert_eq!(error.code, IpcErrorCode::Custom("SYNC_NEEDS_KEY".into()));
        assert_eq!(error.details, Some(json!({ "transient": false })));
        let error = IpcError::from(SyncError::Network("down".into()));
        assert_eq!(error.details, Some(json!({ "transient": true })));
    }

    #[test]
    fn app_sync_loop_starts_only_when_daemon_lacks_browser_sync_v1() {
        assert!(should_run_app_sync_loop(&[]));
        assert!(should_run_app_sync_loop(&[
            "browserRegistryV1".to_string(),
            "vaultBrokerV1".to_string(),
        ]));
        assert!(!should_run_app_sync_loop(&[
            "browserRegistryV1".to_string(),
            BROWSER_SYNC_CAPABILITY.to_string(),
        ]));
    }
}
