//! Thin Tauri command adapter for browser downloads, print/PDF, find, per-site zoom, file
//! chooser and page notifications (`ferryx_browser_desktop::ipc_browser_system`).

use std::sync::Arc;

use tauri::{AppHandle, Runtime, State};

use crate::browser::system::ZoomDirection;
use crate::browser::BrowserManager;
use crate::ipc::error::IpcError;

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_desktop::ipc_browser_system::{cef_clear_find, cef_find, handle_cef_event};
pub use ferryx_browser_desktop::ipc_browser_system::{
    apply_site_zoom, handle_page_notification, on_webview_page_loaded, push_page_permission,
    webview_download_handler, BrowserDownloadPreferences, BrowserFindResultPayload,
    BrowserPdfSavedPayload, BROWSER_FIND_RESULT_EVENT, BROWSER_PDF_SAVED_EVENT,
};
pub(crate) use ferryx_browser_desktop::ipc_browser_system::{
    apply_download_update, download_name_from_url,
};

#[tauri::command]
pub async fn cmd_browser_zoom_step<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    direction: ZoomDirection,
) -> Result<f64, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_zoom_step(
        app, manager, browser_id, direction,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_apply_site_zoom<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<Option<f64>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_apply_site_zoom(
        app, manager, browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_drop_paths<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    paths: Vec<String>,
    x: f64,
    y: f64,
) -> Result<bool, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_drop_paths(app, manager, paths, x, y)
        .await
}

#[tauri::command]
pub async fn cmd_browser_print<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_print(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_save_pdf<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<bool, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_save_pdf(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_set_download_preferences(
    preferences: BrowserDownloadPreferences,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_set_download_preferences(preferences)
        .await
}

#[tauri::command]
pub async fn cmd_browser_download_pause(
    download_id: String,
    pause: bool,
) -> Result<bool, IpcError> {
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_download_pause(download_id, pause).await
}

#[tauri::command]
pub async fn cmd_browser_download_to_folder<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<crate::browser::download::DownloadRecord, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_system::cmd_browser_download_to_folder(
        app, manager, browser_id, url,
    )
    .await
}
