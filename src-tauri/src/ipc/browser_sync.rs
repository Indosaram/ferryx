//! Thin Tauri command adapter for browser sync (`ferryx_browser_desktop::ipc_browser_sync`).

use serde_json::{Map, Value};
use tauri::AppHandle;

use crate::account::browser_sync::SyncMeta;
use crate::browser::sync::keys::EnableOutcome;
use crate::browser::sync::model::{TabSpace, TabsRecord};
use crate::browser::sync::SyncReport;
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_sync::{
    poke, start_sync_loop, SyncStatusView, BROWSER_SYNC_CHANGED_EVENT,
};

#[tauri::command]
pub async fn cmd_browser_sync_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncStatusView, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_status(app).await
}

#[tauri::command]
pub async fn cmd_browser_sync_devices<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<SyncMeta, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_devices(app).await
}

#[tauri::command]
pub async fn cmd_browser_sync_enable<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_name: String,
) -> Result<EnableOutcome, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_enable(app, device_name).await
}

#[tauri::command]
pub async fn cmd_browser_sync_disable<R: tauri::Runtime>(
    app: AppHandle<R>,
    delete_server_data: bool,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_disable(app, delete_server_data)
        .await
}

#[tauri::command]
pub async fn cmd_browser_sync_recover<R: tauri::Runtime>(
    app: AppHandle<R>,
    secret: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_recover(app, secret).await
}

#[tauri::command]
pub async fn cmd_browser_sync_reset_key<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_reset_key(app).await
}

#[tauri::command]
pub async fn cmd_browser_sync_recovery_secret<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_recovery_secret(app).await
}

#[tauri::command]
pub async fn cmd_browser_sync_now<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Option<SyncReport>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_now(app).await
}

#[tauri::command]
pub async fn cmd_browser_sync_remove_device<R: tauri::Runtime>(
    app: AppHandle<R>,
    device_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_remove_device(app, device_id).await
}

#[tauri::command]
pub async fn cmd_browser_sync_publish_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
    spaces: Vec<TabSpace>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_publish_tabs(app, spaces).await
}

#[tauri::command]
pub async fn cmd_browser_sync_publish_settings<R: tauri::Runtime>(
    app: AppHandle<R>,
    values: Map<String, Value>,
    defaults: Map<String, Value>,
) -> Result<Map<String, Value>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_publish_settings(
        app, values, defaults,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sync_remote_tabs<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<TabsRecord>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_sync::cmd_browser_sync_remote_tabs(app).await
}
