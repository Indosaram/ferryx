//! Thin Tauri command adapter for Chromium profile extensions (`ferryx_browser_desktop::ipc_browser_extensions`).

use std::sync::Arc;

use tauri::AppHandle;

use crate::browser::extensions::ExtensionPage;
use crate::browser::{BrowserManager, BrowserState};
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_extensions::{
    list_extensions, remove_extension, EnginePaths, ExtensionsChanged, ExtensionsListing,
    BROWSER_EXTENSIONS_CHANGED_EVENT,
};

#[tauri::command]
pub async fn cmd_browser_extensions_list<R: tauri::Runtime>(
    app: AppHandle<R>,
    profile: Option<String>,
) -> Result<ExtensionsListing, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_extensions_list(app, profile).await
}

#[tauri::command]
pub async fn cmd_browser_extensions_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    profile: Option<String>,
    extension_id: String,
    enabled: bool,
) -> Result<ExtensionsListing, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_extensions_set_enabled(
        app,
        manager,
        profile,
        extension_id,
        enabled,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_extensions_remove<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    profile: Option<String>,
    extension_id: String,
) -> Result<ExtensionsListing, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_extensions_remove(
        app,
        manager,
        profile,
        extension_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_extensions_set_pinned<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    profile: Option<String>,
    extension_id: String,
    pinned: bool,
) -> Result<ExtensionsListing, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_extensions_set_pinned(
        app,
        manager,
        profile,
        extension_id,
        pinned,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_extensions_open_page<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    profile: Option<String>,
    page: ExtensionPage,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_extensions_open_page(
        app, manager, profile, page,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_engine_paths<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<EnginePaths, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_extensions::cmd_browser_engine_paths(app).await
}
