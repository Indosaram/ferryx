//! Thin Tauri command adapter for default-browser registration and sign-in handoff
//! (`ferryx_browser_desktop::ipc_default_browser`).

use std::sync::Arc;

use tauri::{AppHandle, Runtime, State};

use crate::browser::default_browser::{self, DefaultBrowserStatus, MakeDefaultOutcome};
use crate::browser::sign_in_handoff::{AuthCallback, HandoffPlan, SignInBlock};
use crate::browser::BrowserManager;
use crate::ipc::error::IpcError;

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_desktop::ipc_default_browser::on_cef_address;
pub use ferryx_browser_desktop::ipc_default_browser::{
    AuthSessionResult, SIGN_IN_COOKIES_SYNCED_EVENT,
};

pub fn deliver_inbound_url<R: Runtime>(app: &AppHandle<R>, url: &str) -> bool {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_default_browser::deliver_inbound_url(app, url)
}

#[tauri::command]
pub async fn cmd_default_browser_status() -> Result<DefaultBrowserStatus, IpcError> {
    ferryx_browser_desktop::ipc_default_browser::cmd_default_browser_status().await
}

#[tauri::command]
pub async fn cmd_default_browser_make_default() -> Result<MakeDefaultOutcome, IpcError> {
    ferryx_browser_desktop::ipc_default_browser::cmd_default_browser_make_default().await
}

/// Drains the inbound URLs. `mailto_only` leaves web URLs queued: the asking window cannot open
/// them now, and another window, or this one later, still can.
#[tauri::command]
pub async fn cmd_default_browser_take_inbound_urls(
    mailto_only: bool,
) -> Result<Vec<String>, IpcError> {
    if mailto_only {
        return Ok(default_browser::take_inbound_mailto_urls());
    }
    ferryx_browser_desktop::ipc_default_browser::cmd_default_browser_take_inbound_urls().await
}

/// Settings > Mail "Default mail app" row status.
#[tauri::command]
pub async fn cmd_default_mail_status() -> Result<DefaultBrowserStatus, IpcError> {
    ferryx_browser_desktop::ipc_default_browser::cmd_default_mail_status().await
}

/// Registers Ferryx with the OS and asks it to become the default mail app.
#[tauri::command]
pub async fn cmd_default_mail_make_default() -> Result<MakeDefaultOutcome, IpcError> {
    ferryx_browser_desktop::ipc_default_browser::cmd_default_mail_make_default().await
}

#[tauri::command]
pub async fn cmd_browser_detect_sign_in_block(
    url: String,
    title: Option<String>,
) -> Result<SignInBlock, IpcError> {
    ferryx_browser_desktop::ipc_default_browser::cmd_browser_detect_sign_in_block(url, title).await
}

#[tauri::command]
pub async fn cmd_browser_sign_in_handoff_plan<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
    title: Option<String>,
) -> Result<Option<HandoffPlan>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_default_browser::cmd_browser_sign_in_handoff_plan(
        app, manager, browser_id, url, title,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sign_in_auth_session<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    authorize_url: String,
    callback: AuthCallback,
) -> Result<AuthSessionResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_default_browser::cmd_browser_sign_in_auth_session(
        app,
        manager,
        browser_id,
        authorize_url,
        callback,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_sign_in_track(
    manager: State<'_, Arc<BrowserManager>>,
    chromium_browser_id: String,
    profile_id: String,
    target_url: String,
    idp_host: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_default_browser::cmd_browser_sign_in_track(
        manager,
        chromium_browser_id,
        profile_id,
        target_url,
        idp_host,
    )
    .await
}
