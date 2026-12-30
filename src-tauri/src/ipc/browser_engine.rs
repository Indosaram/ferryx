//! Thin Tauri command adapter for browser engine state (`ferryx_browser_desktop::ipc_browser_engine`).

use tauri::AppHandle;

use crate::browser::engine_install;
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_engine::install_error;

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
