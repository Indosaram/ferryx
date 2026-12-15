//! Tauri commands for browser sync, and the background loop that runs a sync cycle.
//!
//! Every store, keystore and HTTP call blocks, so each command and each cycle runs through
//! `run_blocking`. One lock serializes cycles with the commands that change sync state, so turning
//! sync off never races a cycle that is uploading. The loop syncs every few minutes, soon after a
//! local change (`poke`), and backs off exponentially while the server or network fails.
//!
//! Emits `browser_sync_changed` with `{ report?, error? }` after each cycle, and
//! `browser_library_changed` when a cycle changed bookmarks or history.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

use crate::account::browser_sync::SyncMeta;
use crate::browser::library::BrowserLibrary;
use crate::browser::sync::keys::{self, EnableOutcome};
use crate::browser::sync::model::{sanitize_spaces, TabSpace, TabsRecord};
use crate::browser::sync::state::{LastError, SyncState};
use crate::browser::sync::transport::{HttpSyncServer, KeySlot, OsKeySlot, VaultKeyBroker};
use crate::browser::sync::{engine, now_ms, SyncContext, SyncError, SyncReport};
use crate::browser::vault::owner_client::DaemonOwner;
use crate::ipc::browser_library::{library, BROWSER_LIBRARY_CHANGED_EVENT};
use crate::ipc::error::{IpcError, IpcErrorCode};

pub const BROWSER_SYNC_CHANGED_EVENT: &str = "browser_sync_changed";

/// Time between cycles while nothing fails.
const IDLE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Wait after a local change, so a burst of edits syncs as one cycle.
const CHANGE_DEBOUNCE: Duration = Duration::from_secs(5);
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);

static WAKE: OnceLock<Notify> = OnceLock::new();
static CYCLE_LOCK: Mutex<()> = Mutex::new(());

fn wake() -> &'static Notify {
    WAKE.get_or_init(Notify::new)
}

/// Asks the background loop for a cycle soon (bookmark edit, new visit, tabs or settings change).
pub fn poke() {
    wake().notify_one();
}

impl From<SyncError> for IpcError {
    fn from(error: SyncError) -> Self {
        IpcError::new(
            IpcErrorCode::Custom(error.code().to_string()),
            error.to_string(),
        )
        .with_details(json!({ "transient": error.is_transient() }))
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

/// The parts that need no account session: the stores and the state database.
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
    crate::ipc::run_blocking(move || operation(&local).map_err(IpcError::from)).await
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

/// Runs a cycle when sync is on and records its failure. `Ok(None)`: sync is off or this
/// machine is not signed in, so there was nothing to do.
fn run_cycle(local: &Local) -> Result<Option<SyncReport>, SyncError> {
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

/// Starts the background sync loop. Call once from app setup.
pub fn start_sync_loop<R: tauri::Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut failures = 0u32;
        loop {
            let outcome = locked(&app, run_cycle).await;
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
                () = wake().notified() => {
                    // Let a burst of local changes settle; a failing server still gets its backoff.
                    tokio::time::sleep(if failures > 0 { delay } else { CHANGE_DEBOUNCE }).await;
                }
                () = tokio::time::sleep(delay) => {}
            }
        }
    });
}

#[derive(Debug, Clone, Serialize)]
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
}

#[tauri::command]
pub async fn cmd_browser_sync_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncStatusView, IpcError> {
    blocking(&app, |local| {
        let state = local.state()?;
        let config = state.config()?;
        let has_key = config.enabled
            && !config.account_id.is_empty()
            && OsKeySlot::new(&sync_dir(&local.data_dir))
                .load(&config.account_id)?
                .is_some_and(|key| key.key_id() == config.key_id);
        Ok(SyncStatusView {
            signed_in: crate::account::enroll_client::load_account_session().is_some(),
            enabled: config.enabled,
            has_key,
            account_id: config.account_id,
            device_id: config.device_id,
            device_name: config.device_name,
            last_sync_at: config.last_sync_at,
            last_error: state.last_error()?,
        })
    })
    .await
}

/// The account's sync devices, key id and storage use, from the server.
#[tauri::command]
pub async fn cmd_browser_sync_devices<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncMeta, IpcError> {
    locked(&app, |local| local.context()?.0.server.meta()).await
}

#[tauri::command]
pub async fn cmd_browser_sync_enable<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_name: String,
) -> Result<EnableOutcome, IpcError> {
    let outcome = locked(&app, move |local| {
        let (ctx, origin) = local.context()?;
        let outcome = keys::enable(&ctx, &device_name, &origin)?;
        local.state()?.set_last_error(None)?;
        Ok(outcome)
    })
    .await?;
    poke();
    Ok(outcome)
}

#[tauri::command]
pub async fn cmd_browser_sync_disable<R: tauri::Runtime>(
    app: AppHandle<R>,
    delete_server_data: bool,
) -> Result<(), IpcError> {
    locked(&app, move |local| {
        keys::disable(&local.context()?.0, delete_server_data)
    })
    .await
}

#[tauri::command]
pub async fn cmd_browser_sync_recover<R: tauri::Runtime>(
    app: AppHandle<R>,
    secret: String,
) -> Result<(), IpcError> {
    locked(&app, move |local| {
        keys::recover(&local.context()?.0, &secret)
    })
    .await?;
    poke();
    Ok(())
}

/// Replaces the account's key; answers the new recovery secret.
#[tauri::command]
pub async fn cmd_browser_sync_reset_key<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    let secret = locked(&app, |local| keys::reset_key(&local.context()?.0)).await?;
    poke();
    Ok(secret)
}

#[tauri::command]
pub async fn cmd_browser_sync_recovery_secret<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    locked(&app, |local| keys::recovery_secret(&local.context()?.0)).await
}

/// Runs a cycle now and answers what it did.
#[tauri::command]
pub async fn cmd_browser_sync_now<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Option<SyncReport>, IpcError> {
    let outcome = locked(&app, run_cycle).await;
    announce(&app, &outcome);
    outcome
}

#[tauri::command]
pub async fn cmd_browser_sync_remove_device<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_id: String,
) -> Result<(), IpcError> {
    locked(&app, move |local| {
        local.context()?.0.server.delete_device(&device_id)
    })
    .await
}

/// Publishes this device's open Spaces and tabs. Ignored while sync is off.
#[tauri::command]
pub async fn cmd_browser_sync_publish_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
    spaces: Vec<TabSpace>,
) -> Result<(), IpcError> {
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
#[tauri::command]
pub async fn cmd_browser_sync_publish_settings<R: tauri::Runtime>(
    app: AppHandle<R>,
    values: Map<String, Value>,
    defaults: Map<String, Value>,
) -> Result<Map<String, Value>, IpcError> {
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
#[tauri::command]
pub async fn cmd_browser_sync_remote_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<TabsRecord>, IpcError> {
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
}
