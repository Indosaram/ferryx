//! Thin Tauri command adapter for browser site permissions.
//!
//! Pure store/broker live in `ferryx_browser::browser::site_permissions`; desktop hooks and
//! state live in `ferryx_browser_desktop::browser::site_permissions`.

pub use ferryx_browser::browser::site_permissions::*;

#[cfg(all(feature = "desktop", target_os = "linux"))]
pub use ferryx_browser_desktop::browser::site_permissions::linux;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use ferryx_browser_desktop::browser::site_permissions::macos;
#[cfg(all(feature = "desktop", target_os = "windows"))]
pub use ferryx_browser_desktop::browser::site_permissions::windows;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::site_permissions::{
    cef_dismissed, cef_media_access, cef_request, decide, forget_browser, install_webview,
    media_capture, permission_decide, permission_pending, request, request_for_browser, revoke,
    site_decision, site_permission_revoke, site_permissions_list, BROWSER_MEDIA_CAPTURE_EVENT,
    BROWSER_PERMISSION_PROMPT_CLOSED_EVENT, BROWSER_PERMISSION_PROMPT_EVENT,
    BROWSER_SITE_PERMISSIONS_CHANGED_EVENT,
};

#[cfg(feature = "desktop")]
pub fn init<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: std::sync::Arc<crate::browser::BrowserManager>,
) {
    super::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::site_permissions::init(app, manager);
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_permission_decide(
    request_id: u64,
    allow: bool,
    remember: bool,
) -> Result<bool, crate::ipc::error::IpcError> {
    permission_decide(request_id, allow, remember)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_permission_pending(
    browser_id: String,
) -> Result<Vec<PendingPrompt>, crate::ipc::error::IpcError> {
    permission_pending(&browser_id)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_media_capture(
    browser_id: String,
) -> Result<serde_json::Value, crate::ipc::error::IpcError> {
    media_capture(&browser_id)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_site_permissions_list(
) -> Result<Vec<SitePermission>, crate::ipc::error::IpcError> {
    site_permissions_list()
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_site_permission_revoke(
    profile: String,
    origin: String,
    kind: Option<String>,
) -> Result<bool, crate::ipc::error::IpcError> {
    site_permission_revoke(&profile, &origin, kind.as_deref())
}
