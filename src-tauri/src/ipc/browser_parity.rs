//! Thin Tauri command adapter for Maho Browser Aside-parity controls (Adblock, Sub-Profiles,
//! Context Awareness, and Channels) delegating to `ferryx_browser_desktop::ipc_browser_parity`.

use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::browser::{BrowserManager, BrowserState};
use crate::ipc::error::IpcError;
pub use ferryx_browser_desktop::ipc_browser_parity::{
    BrowserAdblockBlockedDomainDto, BrowserAdblockStatusDto, BrowserChannelDto,
    BrowserContextAwarenessStatusDto, BrowserContextHistoryHitDto, BrowserSubProfileDto,
};

#[cfg(feature = "hub")]
async fn fetch_hub_channel_snapshot<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Option<serde_json::Value> {
    use tauri::Manager;
    let daemon = app
        .try_state::<Arc<crate::daemon::client::DaemonClient>>()
        .map(|state| Arc::clone(state.inner()))?;
    ferryx_hub_runtime::ipc_supervisor::supervisor_snapshot(daemon.as_ref(), None)
        .await
        .ok()
}

#[cfg(not(feature = "hub"))]
async fn fetch_hub_channel_snapshot<R: tauri::Runtime>(
    _app: &AppHandle<R>,
) -> Option<serde_json::Value> {
    None
}

#[tauri::command]
pub async fn cmd_browser_adblock_status<R: tauri::Runtime>(
    app: AppHandle<R>,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_adblock_status(app, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_adblock_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_adblock_set_enabled(
        app, enabled, browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_adblock_set_site_exception<R: tauri::Runtime>(
    app: AppHandle<R>,
    host: String,
    allowed: bool,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_adblock_set_site_exception(
        app, host, allowed, browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sub_profiles_list(
    profile_id: String,
) -> Result<Vec<BrowserSubProfileDto>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_sub_profiles_list(profile_id).await
}

#[tauri::command]
pub async fn cmd_browser_sub_profiles_create(
    profile_id: String,
    name: String,
    note: Option<String>,
) -> Result<BrowserSubProfileDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_sub_profiles_create(
        profile_id, name, note,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sub_profiles_update_note(
    profile_id: String,
    name: String,
    note: Option<String>,
) -> Result<BrowserSubProfileDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_sub_profiles_update_note(
        profile_id, name, note,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sub_profiles_remove(
    profile_id: String,
    name: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_sub_profiles_remove(profile_id, name)
        .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn cmd_browser_open_sub_profile_tab<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
    manager: State<'_, Arc<BrowserManager>>,
    profile_id: String,
    sub_profile_name: String,
    url: String,
    browser_id: Option<String>,
    visible: Option<bool>,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_open_sub_profile_tab(
        app,
        window,
        manager,
        profile_id,
        sub_profile_name,
        url,
        browser_id,
        visible,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_context_awareness_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<BrowserContextAwarenessStatusDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_context_awareness_status(app).await
}

#[tauri::command]
pub async fn cmd_browser_context_awareness_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
) -> Result<BrowserContextAwarenessStatusDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_context_awareness_set_enabled(
        app, enabled,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_context_awareness_search<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<BrowserContextHistoryHitDto>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_context_awareness_search(
        app, query, limit,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_channels_list<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<BrowserChannelDto>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    let snapshot = fetch_hub_channel_snapshot(&app).await;
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_channels_list_with_snapshot(
        app, snapshot,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_channel_set_routing<R: tauri::Runtime>(
    app: AppHandle<R>,
    channel_id: String,
    enabled: bool,
) -> Result<BrowserChannelDto, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    let snapshot = fetch_hub_channel_snapshot(&app).await;
    ferryx_browser_desktop::ipc_browser_parity::cmd_browser_channel_set_routing_with_snapshot(
        app, channel_id, enabled, snapshot,
    )
    .await
}
