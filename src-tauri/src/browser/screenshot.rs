//! Thin Tauri command adapter for `ferryx_browser_desktop::browser::screenshot`.

pub use ferryx_browser_desktop::browser::screenshot::*;

use std::sync::Arc;
use tauri::State;

use crate::browser::remote_service::BrowserRemoteService;
use crate::browser::BrowserManager;

#[tauri::command]
pub fn cmd_browser_snapshot_capability(
    service: State<'_, Arc<BrowserRemoteService>>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: Option<String>,
) -> BrowserSnapshotCapability {
    snapshot_capability(service.inner(), manager.inner(), browser_id)
}
