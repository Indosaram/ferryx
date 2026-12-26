//! Thin Tauri command adapter for browser data import (`ferryx_browser_desktop::ipc_browser_import`).

use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::browser::import::run::ImportSource;
use crate::browser::import::{ImportReport, ImportTypeResult};
use crate::browser::BrowserManager;
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_import::{
    BrowserImportPasswordFileRequest, BrowserImportRunRequest,
};

#[tauri::command]
pub async fn cmd_browser_import_sources() -> Result<Vec<ImportSource>, IpcError> {
    ferryx_browser_desktop::ipc_browser_import::cmd_browser_import_sources().await
}

#[tauri::command]
pub async fn cmd_browser_import_run<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserImportRunRequest,
) -> Result<ImportReport, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_import::cmd_browser_import_run(app, manager, request).await
}

#[tauri::command]
pub async fn cmd_browser_import_cancel() -> Result<bool, IpcError> {
    ferryx_browser_desktop::ipc_browser_import::cmd_browser_import_cancel().await
}

#[tauri::command]
pub async fn cmd_browser_import_password_file<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserImportPasswordFileRequest,
) -> Result<ImportTypeResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_import::cmd_browser_import_password_file(
        app, manager, request,
    )
    .await
}
