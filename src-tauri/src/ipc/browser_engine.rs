//! Thin Tauri command adapter for browser engine state (`ferryx_browser_desktop::ipc_browser_engine`).

use std::sync::Arc;

use tauri::AppHandle;

use crate::browser::engine_install::{self, EngineFallbackNotice};
use crate::browser::{BrowserEngine, BrowserManager};
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_engine::{
    fall_back_to_system_webview, install_error, EngineSwitchScope, TabEngineChoice,
    BROWSER_ENGINE_FALLBACK_EVENT,
};

#[tauri::command]
pub async fn cmd_browser_engine_take_fallback(
    browser_id: String,
) -> Result<Option<EngineFallbackNotice>, IpcError> {
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_engine_take_fallback(browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_open_in_system_engine<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_open_in_system_engine(
        app, manager, browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_tab_engine_choice<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<TabEngineChoice, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_tab_engine_choice(
        app, manager, browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_switch_engine<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
    engine: BrowserEngine,
    scope: EngineSwitchScope,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_switch_engine(
        app, manager, browser_id, engine, scope,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_site_engine_set<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
    engine: BrowserEngine,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_site_engine_set(app, url, engine).await
}

#[tauri::command]
pub async fn cmd_browser_site_engines_list<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<(String, BrowserEngine)>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_site_engines_list(app).await
}

#[tauri::command]
pub async fn cmd_browser_site_engine_forget<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_site_engine_forget(app, url).await
}

#[tauri::command]
pub async fn cmd_browser_engine_check_update<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::UpdateCheck, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_engine_check_update(app).await
}

#[tauri::command]
pub async fn cmd_browser_engine_rollback<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::EngineStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_engine::cmd_browser_engine_rollback(app).await
}
