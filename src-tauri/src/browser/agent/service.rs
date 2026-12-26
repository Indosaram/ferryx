//! Thin Tauri command and desktop-hook adapter for `ferryx_browser_desktop::browser::agent::service`.

pub use ferryx_browser_desktop::browser::agent::service::{
    act_fence, admit_cli, agent_overview, agent_reclaim, agent_resolve, agent_revoke,
    agent_set_settings, announce_lease_changes, approval_reshow_left, attend, await_resolution,
    check_fence, controller_summary, desktop_only, desktop_touched, ensure_loaded, execute_read,
    execute_tab_lease, filter_response, frame_origin_granted, note_approval_answered,
    origin_has_eval_grant, persist, recheck_act, request_help, settle_spent_capability, tab_closed,
    with_resolved_tab, with_state, ActFence, Admission, Admitted, AgentOverview, AgentSettings,
    ACT_FENCE, ADMITTED_CONTROLLER, APPROVAL_RESHOW_GRACE, BROWSER_AGENT_APPROVALS_EVENT, RESOLVED,
    SERVICE,
};
#[cfg(all(
    test,
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_desktop::browser::agent::service::{
    admitted_act_fence_for_test, with_state_for_test,
};
#[cfg(test)]
pub use ferryx_browser_desktop::browser::agent::service::{
    lease_tab_for_test, tab_lease_epoch_for_test,
};

use tauri::AppHandle;

use super::catalog::GrantScope;
use super::protocol::{ApprovalId, ApprovalResolution, ControllerId};
use crate::browser::BrowserManager;
use crate::ipc::browser_cli::{BrowserVaultCliAction, ControllerAuth, VaultCliReply};
use crate::ipc::error::IpcError;

pub fn notify_approvals<R: tauri::Runtime>(app: &AppHandle<R>) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::notify_approvals(app);
}

pub fn depart<R: tauri::Runtime>(app: &AppHandle<R>, controller: ControllerId) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::depart(app, controller);
}

pub fn withdraw_approval<R: tauri::Runtime>(app: &AppHandle<R>, approval: &str) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::withdraw_approval(app, approval);
}

pub async fn request_pairing<R: tauri::Runtime>(
    app: &AppHandle<R>,
    controller: &str,
    label: &str,
    secret: &str,
) -> Result<ApprovalId, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::request_pairing(app, controller, label, secret)
        .await
}

pub async fn request_grant<R: tauri::Runtime>(
    app: &AppHandle<R>,
    auth: &ControllerAuth,
    origin: Option<&str>,
    scopes: &[GrantScope],
    tool: Option<&str>,
    path: Option<&str>,
) -> Result<ApprovalId, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::request_grant(
        app, auth, origin, scopes, tool, path,
    )
    .await
}

pub async fn revoke_self<R: tauri::Runtime>(
    app: &AppHandle<R>,
    auth: &ControllerAuth,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::revoke_self(app, auth).await
}

pub async fn execute_vault<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    action: BrowserVaultCliAction,
) -> Result<VaultCliReply, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::service::execute_vault(app, manager, browser_id, action)
        .await
}

#[tauri::command]
pub async fn cmd_browser_agent_overview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<AgentOverview, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    agent_overview(webview).await
}

#[tauri::command]
pub async fn cmd_browser_agent_resolve<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    approval_id: String,
    resolution: ApprovalResolution,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    agent_resolve(app, webview, approval_id, resolution).await
}

#[tauri::command]
pub async fn cmd_browser_agent_revoke<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    controller_id: String,
    origin: Option<String>,
) -> Result<bool, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    agent_revoke(app, webview, controller_id, origin).await
}

#[tauri::command]
pub async fn cmd_browser_agent_reclaim<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    browser_id: String,
    reclaim: bool,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    agent_reclaim(webview, browser_id, reclaim).await
}

#[tauri::command]
pub async fn cmd_browser_agent_set_settings<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    settings: AgentSettings,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    agent_set_settings(webview, settings).await
}
