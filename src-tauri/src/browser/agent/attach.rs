//! Thin Tauri command adapter for `ferryx_browser_desktop::browser::agent::attach`.

pub use ferryx_browser_desktop::browser::agent::attach::*;

use std::sync::Arc;
use tauri::{AppHandle, State};

use crate::browser::BrowserManager;
use crate::ipc::error::IpcError;

#[tauri::command]
pub async fn cmd_browser_agent_attach<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    label: String,
) -> Result<AttachReply, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    attach_agent(app, webview, manager.inner(), browser_id, label).await
}

#[tauri::command]
pub async fn cmd_browser_page_context<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    allow_private: Option<bool>,
) -> Result<PageContext, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    page_context(app, webview, manager.inner(), browser_id, allow_private).await
}
