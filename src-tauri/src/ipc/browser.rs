//! Thin Tauri command adapter for browser tab lifecycle, automation, remote command execution,
//! and local file-link admission (`cmd_open_file_path`).
//!
//! Pure script builders, parsers, URL/cookie/state helpers live in
//! `ferryx_browser_host::{browser_input, ipc_browser_pure}`. Desktop webview/CEF orchestration
//! lives in `ferryx_browser_desktop::ipc_browser`.

use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::browser::{
    BrowserAutomationRequest, BrowserAutomationSnapshot, BrowserDialogEntry,
    BrowserDialogHandleRequest, BrowserDialogPolicyRequest, BrowserDownloadRequest,
    BrowserFindResult, BrowserManager, BrowserMediaControlResult, BrowserSessionSummary,
    BrowserState, CreateBrowserRequest, ImportBrowserCookiesRequest, ImportBrowserCookiesResult,
    ImportInstalledBrowserCookiesRequest, ImportInstalledBrowserCookiesResult, LogicalRect,
};
use crate::ipc::error::IpcError;

pub use ferryx_browser_host::browser_input::*;
pub use ferryx_browser_host::ipc_browser_pure::{
    build_cookie_script, build_storage_script_extended, build_wait_condition_script,
    identify_browser_session, parse_document_cookie, parse_eval_boolean, parse_storage_result,
    record_session_created, truncate_eval_result, BrowserCookieParams, BrowserPersistentState,
    BrowserStorageParams, DaemonReclaimTransport, EngineInstallProgress, PureGuiMode,
    BROWSER_DUMP_STATE_SCRIPT, BROWSER_ENGINE_INSTALL_PROGRESS_EVENT, BROWSER_SESSION_SUPERSEDED,
    BROWSER_STATE_CHANGED_EVENT,
};

#[cfg(target_os = "windows")]
pub use ferryx_browser_desktop::ipc_browser::forward_frame_focus;
pub(crate) use ferryx_browser_desktop::ipc_browser::{
    arm_agent_dialogs, clear_webview_open_dialog, dispatch_trusted_action, engine_data_dir,
    engine_inactive_reason, eval_webview, history_navigation, list_tabs, parse_hex_color,
    trusted_bridge_sink, webview_dialog_policy_script, ENGINE_EXECUTABLE,
};
pub use ferryx_browser_desktop::ipc_browser::{
    browser_automation_act, browser_automation_snapshot, browser_download_with_session,
    browser_get_dialogs, browser_handle_dialog, browser_set_dialog_policy, console_browser_session,
    cookies_browser_session, eval_browser_session, focus_app_webview, focus_browser_session,
    highlight_browser_session, highlight_browser_session_with_duration, load_browser_state_session,
    navigate_browser_session, navigate_browser_session_with_context,
    present_browser_session_window, save_browser_state_session, screenshot_browser_session,
    set_browser_session_visible, storage_browser_session_extended, switch_to_browser_tab,
    wait_browser_session, wait_browser_session_with_timeout, GuiBrowserCommandExecutor,
};
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub(crate) use ferryx_browser_desktop::ipc_browser::{
    create_cef_browser_session, ensure_cef_engine, reload_engine_tab,
};

pub fn install_browser_state_emitter<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::install_browser_state_emitter(app, manager);
}

pub async fn create_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::create_browser_session(app, manager, request).await
}

pub async fn create_browser_session_with_opener<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::create_browser_session_with_opener(
        app, manager, request, opener,
    )
    .await
}

pub async fn create_browser_session_in_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
    host_window: Option<tauri::Window<R>>,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::create_browser_session_in_window(
        app,
        manager,
        request,
        opener,
        host_window,
    )
    .await
}

pub async fn close_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    expected_session_sequence: Option<u64>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::close_browser_session(
        app,
        manager,
        browser_id,
        expected_session_sequence,
    )
    .await
}

#[cfg(target_os = "macos")]
pub(crate) fn follow_app_window<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    manager: &BrowserManager,
) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::follow_app_window(window, manager);
}

pub(crate) fn note_user_page_focused<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    window_label: Option<&str>,
    browser_id: &str,
) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::note_user_page_focused(
        app,
        manager,
        window_label,
        browser_id,
    );
}

// ---------------------------------------------------------------------------------------------
// Thin #[tauri::command] wrappers
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn cmd_browser_create<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
) -> Result<BrowserState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_create(app, window, manager, request, opener)
        .await
}

#[tauri::command]
pub async fn cmd_browser_open_devtools<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_open_devtools(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_inject_element_picker<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_inject_element_picker(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_remove_element_picker<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_remove_element_picker(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_finish_element_pick<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    png_base64: Option<String>,
) -> Result<crate::remote::design_mode::DesignModeSnapshot, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_finish_element_pick(
        app, manager, browser_id, png_base64,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_pick_element_start<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_pick_element_start(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_pick_element_cancel<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_pick_element_cancel(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_pick_element_finish<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<crate::browser::agent::cdp::PickedElementPayload, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_pick_element_finish(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_pick_element_at_point<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    x: f64,
    y: f64,
) -> Result<crate::browser::agent::cdp::PickedElementPayload, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_pick_element_at_point(
        app, manager, browser_id, x, y,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_external_chrome_list_targets(
    enabled: bool,
    port: Option<u16>,
) -> Result<Vec<crate::browser::agent::external_chrome::ExternalChromeTarget>, IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_external_chrome_list_targets(enabled, port)
        .await
}

#[tauri::command]
pub async fn cmd_browser_external_chrome_check_auth_wall(
    enabled: bool,
    port: Option<u16>,
    target_id: String,
    initial_url: String,
) -> Result<Option<crate::browser::agent::external_chrome::ExternalChromeAuthWallSignal>, IpcError>
{
    ferryx_browser_desktop::ipc_browser::cmd_browser_external_chrome_check_auth_wall(
        enabled,
        port,
        target_id,
        initial_url,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_navigate<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_navigate(app, manager, browser_id, url).await
}

#[tauri::command]
pub async fn cmd_browser_go_back<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_go_back(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_go_forward<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_go_forward(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_import_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: ImportBrowserCookiesRequest,
) -> Result<ImportBrowserCookiesResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_import_cookies(app, manager, request).await
}

#[tauri::command]
pub async fn cmd_browser_import_installed_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: ImportInstalledBrowserCookiesRequest,
) -> Result<ImportInstalledBrowserCookiesResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_import_installed_cookies(app, manager, request)
        .await
}

#[tauri::command]
pub async fn cmd_browser_reload<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    ignore_cache: Option<bool>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_reload(app, manager, browser_id, ignore_cache)
        .await
}

#[tauri::command]
pub async fn cmd_browser_set_bounds<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    bounds: LogicalRect,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_bounds(app, manager, browser_id, bounds)
        .await
}

#[tauri::command]
pub async fn cmd_browser_set_visible<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    visible: bool,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_visible(app, manager, browser_id, visible)
        .await
}

#[tauri::command]
pub async fn cmd_browser_set_appearance<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    appearance: crate::browser::model::BrowserAppearance,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_appearance(app, manager, appearance).await
}

#[tauri::command]
pub async fn cmd_browser_get_scroll<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<ferryx_browser_desktop::ipc_browser::BrowserScrollState, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_get_scroll(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_set_scroll<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    x: f64,
    y: f64,
    expected_url: Option<String>,
) -> Result<bool, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_scroll(
        app,
        manager,
        browser_id,
        x,
        y,
        expected_url,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_set_zoom<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    zoom_factor: f64,
) -> Result<f64, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_zoom(app, manager, browser_id, zoom_factor)
        .await
}

#[tauri::command]
pub async fn cmd_browser_focus<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    address: Option<bool>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_focus(app, manager, browser_id, address).await
}

#[tauri::command]
pub async fn cmd_browser_focus_app<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_focus_app(app, window).await
}

#[tauri::command]
pub async fn cmd_browser_get_state(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<BrowserState, IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_get_state(manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_find<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    query: String,
    backwards: bool,
) -> Result<BrowserFindResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_find(
        app, manager, browser_id, query, backwards,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_clear_find<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_clear_find(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_media_control<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    action: String,
    position_ms: Option<u64>,
) -> Result<BrowserMediaControlResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_media_control(
        app,
        manager,
        browser_id,
        action,
        position_ms,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_download(url: String, file_path: String) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_download(url, file_path).await
}

#[tauri::command]
pub async fn cmd_browser_download_with_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDownloadRequest,
) -> Result<crate::browser::download::DownloadRecord, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_download_with_cookies(app, manager, request)
        .await
}

#[tauri::command]
pub async fn cmd_browser_download_list(
) -> Result<Vec<crate::browser::download::DownloadRecord>, IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_download_list().await
}

#[tauri::command]
pub async fn cmd_browser_download_cancel(download_id: String) -> Result<bool, IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_download_cancel(download_id).await
}

#[tauri::command]
pub async fn cmd_browser_handle_dialog<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDialogHandleRequest,
) -> Result<BrowserDialogEntry, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_handle_dialog(app, manager, request).await
}

#[tauri::command]
pub async fn cmd_browser_get_dialogs<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<Vec<BrowserDialogEntry>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_get_dialogs(app, manager, browser_id).await
}

#[tauri::command]
pub async fn cmd_browser_page_translate<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    script: String,
) -> Result<serde_json::Value, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_page_translate(
        app, manager, browser_id, script,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_set_dialog_policy<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDialogPolicyRequest,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_dialog_policy(app, manager, request).await
}

#[tauri::command]
pub async fn cmd_browser_automation_snapshot<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<BrowserAutomationSnapshot, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_automation_snapshot(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_automation_act<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserAutomationRequest,
) -> Result<crate::browser::model::BrowserActOutcome, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_automation_act(app, manager, request).await
}

#[tauri::command]
pub async fn cmd_browser_close<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    session_sequence: Option<u64>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_close(
        app,
        manager,
        browser_id,
        session_sequence,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_list(
    manager: State<'_, Arc<BrowserManager>>,
) -> Result<Vec<BrowserSessionSummary>, IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_list(manager).await
}

#[tauri::command]
pub async fn cmd_browser_set_suspended(
    manager: State<'_, Arc<BrowserManager>>,
    tabs: Vec<crate::browser::SuspendedBrowser>,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_set_suspended(manager, tabs).await
}

#[tauri::command]
pub async fn cmd_browser_profile_delete_data<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    profile_id: String,
) -> Result<ferryx_browser_desktop::ipc_browser::BrowserProfileDeleteResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_profile_delete_data(app, manager, profile_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_engine_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_status(app).await
}

#[tauri::command]
pub async fn cmd_browser_engine_install<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_install(app).await
}

#[tauri::command]
pub async fn cmd_browser_engine_install_bundled<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_install_bundled(app).await
}

#[tauri::command]
pub async fn cmd_browser_engine_remove<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_remove(app).await
}

#[tauri::command]
pub fn cmd_browser_engine_offscreen<R: tauri::Runtime>(app: AppHandle<R>) -> bool {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_offscreen(app)
}

#[tauri::command]
pub fn cmd_browser_engine_draws_chrome<R: tauri::Runtime>(
    app: AppHandle<R>,
    browser_id: Option<String>,
) -> bool {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_engine_draws_chrome(app, browser_id)
}

#[tauri::command]
pub async fn cmd_browser_open_external(url: String) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_open_external(url).await
}

#[tauri::command]
pub async fn cmd_browser_open_contact_uri(url: String) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_open_contact_uri(url).await
}

#[tauri::command]
pub async fn cmd_browser_answer_challenge(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    challenge_id: String,
    answer: crate::browser::model::BrowserChallengeAnswer,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_answer_challenge(
        manager,
        browser_id,
        challenge_id,
        answer,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_open_external_scheme(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_open_external_scheme(manager, browser_id, url)
        .await
}

#[tauri::command]
pub async fn cmd_browser_dismiss_new_window_offer(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_dismiss_new_window_offer(
        manager, browser_id, url,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_decline_native_popup(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    new_browser_id: String,
) -> Result<(), IpcError> {
    ferryx_browser_desktop::ipc_browser::cmd_browser_decline_native_popup(
        manager,
        browser_id,
        new_browser_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_capture_thumbnail<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_capture_thumbnail(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_capture_still<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    width: u32,
    height: u32,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_capture_still(
        app, manager, browser_id, width, height,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_highlight<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    selector: String,
) -> Result<crate::browser::picker::BrowserHighlightResult, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_highlight(app, manager, browser_id, selector)
        .await
}

#[tauri::command]
pub async fn cmd_browser_remote_reclaim<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<u64, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_remote_reclaim(app).await
}

#[tauri::command]
pub async fn cmd_browser_remote_revoke<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<u64, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser::cmd_browser_remote_revoke(app).await
}

// ---------------------------------------------------------------------------------------------
// App-shell-only daemon reclaim transport (bridges RemoteGatewayManager + DaemonClient)
// ---------------------------------------------------------------------------------------------

pub struct ProductionDaemonReclaimTransport {
    remote_manager: Arc<crate::ipc::remote::RemoteGatewayManager>,
    daemon_client: Arc<crate::daemon::client::DaemonClient>,
}

impl ProductionDaemonReclaimTransport {
    pub fn new(
        remote_manager: Arc<crate::ipc::remote::RemoteGatewayManager>,
        daemon_client: Arc<crate::daemon::client::DaemonClient>,
    ) -> Self {
        Self {
            remote_manager,
            daemon_client,
        }
    }
}

impl DaemonReclaimTransport for ProductionDaemonReclaimTransport {
    fn reclaim_daemon_broker<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>>
    {
        Box::pin(async move {
            // 1. Authoritative in-process state if present
            if let Some(state) = self.remote_manager.state() {
                let leases = state.admission_controller.reclaim_desktop_all();
                return Ok(leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1));
            }

            // 2. Authoritative daemon-side reclaim: revoke control permissions & clear active selection.
            // Every failure propagates: reporting a reclaim that left a device in control is a
            // security-relevant false success. All revokes are attempted before the first error returns.
            let devices = self.daemon_client.remote_list_devices().await?;
            let mut first_error = None;
            for dev in devices {
                if dev.permission == crate::remote::DevicePermission::Control {
                    if let Err(error) = self.daemon_client.remote_revoke_device(&dev.id).await {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if let Err(error) = self.daemon_client.remote_set_active_selection(None).await {
                first_error.get_or_insert(error);
            }
            if let Some(error) = first_error {
                return Err(error);
            }

            let epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
            Ok(epoch)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// File-link open & admission (bridges file_link + file_preview_contract + DaemonClient)
// ---------------------------------------------------------------------------------------------

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn cmd_open_file_path<R: tauri::Runtime>(
    app: AppHandle<R>,
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
) -> Result<bool, IpcError> {
    open_file_path_admitted(
        Some(daemon_client.inner()),
        path,
        cwd,
        session_id,
        workspace_id,
        line,
        col,
        editor,
        crate::ipc::file_preview_contract::app_remote_files_root(&app),
    )
    .await
}

/// Testable core of `cmd_open_file_path`, independent of Tauri state.
pub async fn open_file_path_request(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
) -> Result<bool, IpcError> {
    open_file_path_admitted(
        daemon_client,
        path,
        cwd,
        session_id,
        None,
        line,
        col,
        editor,
        None,
    )
    .await
}

/// [`open_file_path_request`] with the remote-files cache root that remote
/// sessions may open fetched files from, and the caller's workspace id that
/// decides whether a failed session lookup may fall back to the local disk.
#[allow(clippy::too_many_arguments)]
pub async fn open_file_path_admitted(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
    remote_files_root: Option<std::path::PathBuf>,
) -> Result<bool, IpcError> {
    let editor = crate::ipc::file_link::EditorTarget::parse(editor.as_deref())?;
    let cwd = admit_file_open(
        daemon_client,
        &path,
        cwd,
        session_id,
        workspace_id,
        editor,
        remote_files_root,
    )
    .await?;

    crate::ipc::run_blocking::<bool, _>(move || {
        crate::ipc::file_link::open_file_link_blocking(&path, cwd.as_deref(), line, col, editor)
    })
    .await
}

/// Admission half of [`open_file_path_admitted`]: resolves the cwd the open may
/// use and refuses OS-opener launches of fetched remote-files cache files that
/// are not passive documents. Never launches anything.
pub async fn admit_file_open(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: &str,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    editor: crate::ipc::file_link::EditorTarget,
    remote_files_root: Option<std::path::PathBuf>,
) -> Result<Option<String>, IpcError> {
    let session_id = session_id.filter(|id| !id.is_empty());
    let path = path.to_string();

    let admission = match session_id.as_deref() {
        Some(session_id) => {
            let session = resolve_session_cwd(daemon_client, session_id).await;
            let admit_path = path.clone();
            let fallback_cwd = cwd.clone().map(std::path::PathBuf::from);
            let root = remote_files_root.clone();
            crate::ipc::run_blocking(move || {
                crate::ipc::file_preview_contract::admit_session_cwd_admission(
                    &admit_path,
                    session,
                    workspace_id.as_deref(),
                    fallback_cwd,
                    root.as_deref(),
                )
            })
            .await?
        }
        None => crate::ipc::file_preview_contract::SessionCwdAdmission::Cwd(None),
    };
    let admitted_from_cache =
        admission == crate::ipc::file_preview_contract::SessionCwdAdmission::FetchedRemoteFile;
    let resolved_cwd = admission.cwd();
    let cwd = if session_id.is_some() {
        if resolved_cwd.is_none()
            && !crate::ipc::file_link::is_absolute_token(&path)
            && !path.starts_with('~')
        {
            return Err(IpcError::new(
                crate::ipc::error::IpcErrorCode::Unsupported,
                "The terminal's current directory could not be read. Use an absolute file path.",
            ));
        }
        resolved_cwd.map(|cwd| cwd.to_string_lossy().into_owned())
    } else {
        cwd
    };

    let guard_cwd = cwd.clone();
    crate::ipc::run_blocking(move || {
        let Ok(token) = crate::ipc::file_link::sanitize_path_token(&path) else {
            return Ok(());
        };
        let candidate = crate::ipc::file_link::resolve_file_link(
            token,
            guard_cwd.as_deref(),
            crate::ipc::file_link::home_dir(),
        );
        crate::ipc::file_preview_contract::ensure_remote_cache_launchable(
            &candidate,
            editor,
            remote_files_root.as_deref(),
            admitted_from_cache,
        )
    })
    .await?;
    Ok(cwd)
}

async fn resolve_session_cwd(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    session_id: &str,
) -> Result<Option<std::path::PathBuf>, IpcError> {
    crate::ipc::file_preview_contract::resolve_local_session_cwd(daemon_client, session_id).await
}

// ---------------------------------------------------------------------------------------------
// App-shell integration tests (WindowRegistry, browser_cli, file_link, RemoteGatewayManager)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod app_shell_tests {
    use std::sync::Mutex as StdMutex;

    use tauri::Listener;

    use super::*;
    use crate::browser::{
        BrowserPageFocusedPayload, TrustedBridgeKind, BROWSER_OPEN_REQUESTED_EVENT,
        BROWSER_PAGE_FOCUSED_EVENT,
    };
    use crate::ipc::error::IpcErrorCode;

    fn session(manager: &BrowserManager, browser_id: &str, kind: TrustedBridgeKind) {
        manager
            .register_session(CreateBrowserRequest {
                browser_id: Some(browser_id.into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://a.test/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: None,
            })
            .unwrap();
        manager.set_trusted_bridge(browser_id, kind);
    }

    /// F_links r5 N4: a native open request goes only to the window that owns the opener tab,
    /// so a second window (one showing a remote host, say) can neither create nor decline it.
    #[test]
    fn a_native_open_request_reaches_only_the_opener_window() {
        crate::browser::desktop_hooks::ensure_installed();
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            let built = tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .unwrap();
            let window = built.as_ref().window();
            let (sender, received) = std::sync::mpsc::channel::<String>();
            let sender = StdMutex::new(sender);
            window.listen(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            });
            (built, received)
        };
        let (_main, main_requests) = window("main");
        let (_second, second_requests) = window("ws-second");
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "pop-w", TrustedBridgeKind::Isolated);
        crate::window_registry::record_owner(app.handle(), "pop-w", "ws-second");
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        manager.record_native_user_initiated("pop-w", url.as_str(), std::time::Instant::now());
        ferryx_browser_desktop::ipc_browser::handle_native_new_window(
            app.handle(),
            &manager,
            "pop-w",
            &url,
        );
        second_requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the opener's window gets the request");
        assert!(
            main_requests.try_recv().is_err(),
            "another window got the opener's open request"
        );
    }

    #[test]
    fn a_browser_page_focus_reaches_only_the_owning_window_and_skips_programmatic() {
        crate::browser::desktop_hooks::ensure_installed();
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            let built = tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .unwrap();
            let win = built.as_ref().window();
            let (sender, received) = std::sync::mpsc::channel::<String>();
            let sender = StdMutex::new(sender);
            win.listen(BROWSER_PAGE_FOCUSED_EVENT, move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            });
            (built, received)
        };
        let (_main, main_focuses) = window("main");
        let (_second, second_focuses) = window("ws-second");
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "pane-a", TrustedBridgeKind::Isolated);
        session(&manager, "pane-b", TrustedBridgeKind::Isolated);
        crate::window_registry::record_owner(app.handle(), "pane-a", "ws-second");
        crate::window_registry::record_owner(app.handle(), "pane-b", "ws-second");

        note_user_page_focused(app.handle(), &manager, None, "pane-b");
        let payload = second_focuses
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("owning window gets browser_page_focused");
        assert_eq!(
            serde_json::from_str::<BrowserPageFocusedPayload>(&payload).unwrap(),
            BrowserPageFocusedPayload {
                browser_id: "pane-b".into(),
            }
        );
        assert!(
            main_focuses.try_recv().is_err(),
            "unrelated window must not get browser_page_focused"
        );

        note_user_page_focused(app.handle(), &manager, Some("ws-second"), "pane-b");
        assert!(second_focuses.try_recv().is_err());

        manager.begin_programmatic_page_focus(Some("ws-second"), "pane-a", false);
        note_user_page_focused(app.handle(), &manager, Some("ws-second"), "pane-a");
        assert!(second_focuses.try_recv().is_err());
    }

    /// F_links r6 D3: a system-webview opener tab has no recorded owner unless its creation
    /// records one, so its open requests must follow the window hosting its webview, not fall
    /// back to the primary window.
    #[test]
    fn a_webview_opener_routes_to_the_window_hosting_its_webview() {
        crate::browser::desktop_hooks::ensure_installed();
        let manager = Arc::new(BrowserManager::new());
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .manage(Arc::clone(&manager))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let _main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let second =
            tauri::WebviewWindowBuilder::new(&app, "ws-second", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        session(&manager, "pop-v", TrustedBridgeKind::Isolated);
        let label = manager.get_state("pop-v").unwrap().webview_label;
        second
            .as_ref()
            .window()
            .add_child(
                tauri::webview::WebviewBuilder::new(label, tauri::WebviewUrl::default()),
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(10.0, 10.0),
            )
            .unwrap();
        assert_eq!(
            ferryx_browser_desktop::ipc_browser::opener_window_label(app.handle(), "pop-v")
                .as_deref(),
            Some("ws-second")
        );
        assert_eq!(
            ferryx_browser_desktop::ipc_browser::opener_window_label(app.handle(), "unknown-tab")
                .as_deref(),
            Some("main")
        );
    }

    fn fn_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("missing {signature}"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").unwrap_or(rest.len())]
    }

    /// Retry on a load-error panel reloads through these commands: each must load the failed
    /// address (`failed_load_url`) before falling back to the engine reload of the committed page.
    #[test]
    fn reload_after_a_failed_load_loads_the_failed_address() {
        let browser = include_str!("../../../crates/ferryx-browser-desktop/src/ipc_browser.rs")
            .replace("\r\n", "\n");
        let cli = include_str!("../../../crates/ferryx-browser-desktop/src/ipc_browser_cli.rs")
            .replace("\r\n", "\n");
        let remote_reload = &browser[browser
            .find("\"reload\" => {")
            .expect("remote executor reload arm")..];
        for (name, body) in [
            (
                "cmd_browser_reload",
                fn_body(&browser, "pub async fn cmd_browser_reload<"),
            ),
            (
                "reload_browser_session",
                fn_body(&cli, "async fn reload_browser_session<"),
            ),
            ("remote executor reload", remote_reload),
        ] {
            let retry = body
                .find("failed_load_url(")
                .unwrap_or_else(|| panic!("{name} must load the failed address"));
            let reload = body
                .find("begin_reload(")
                .unwrap_or_else(|| panic!("{name} must still reload"));
            assert!(
                retry < reload,
                "{name}: the failed address is checked before the engine reload"
            );
            assert!(
                body[retry..reload].contains("navigate_browser_session"),
                "{name} navigates to it"
            );
        }
    }

    #[tokio::test]
    async fn test_cmd_open_file_path_rejects_nonexistent_file() {
        let error = super::open_file_path_request(
            None,
            "/nonexistent/file/path/that/does/not/exist.txt".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("missing paths must error, never report a silent false");
        assert_eq!(error.code, IpcErrorCode::InvalidPath);
    }

    #[test]
    fn test_cmd_open_file_path_resolves_relative_with_cwd() {
        use crate::ipc::file_link::resolve_file_link;
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let resolved = resolve_file_link("Cargo.toml", Some(manifest_dir), None);
        assert_eq!(
            resolved,
            std::path::Path::new(manifest_dir).join("Cargo.toml")
        );
        assert!(resolved.is_file());
    }

    #[tokio::test]
    async fn test_r6_5_cmd_browser_remote_reclaim_rejects_missing_transport_in_daemon_mode() {
        use tauri::Manager;
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);

        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert_eq!(
            res.expect_err("Must reject missing DaemonReclaimTransport in daemon mode")
                .code,
            IpcErrorCode::BrowserHostUnavailable
        );
    }

    #[tokio::test]
    async fn test_r6_5_pure_gui_mode_allows_local_fallback() {
        use tauri::Manager;
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let broker = Arc::new(crate::browser::remote_driver::RemoteDriverBroker::new());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);
        app.manage(broker);
        app.manage(PureGuiMode(true));

        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert!(
            res.is_ok(),
            "PureGuiMode(true) must allow local broker fallback"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_reclaim_transport_fails_when_daemon_is_unreachable() {
        let directory = tempfile::tempdir().expect("tempdir");
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::existing_only_at(
            directory.path().join("daemon.sock"),
            std::time::Duration::ZERO,
        ));
        let remote_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            Arc::clone(&daemon_client),
        ));
        let transport = ProductionDaemonReclaimTransport::new(remote_manager, daemon_client);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transport.reclaim_daemon_broker(),
        )
        .await
        .expect("reclaim against an absent daemon must settle");
        assert!(
            res.is_err(),
            "reclaim must not report success when the daemon could not revoke control, got {res:?}"
        );
    }

    #[tokio::test]
    async fn test_r6_5_daemon_reclaim_transport_routes_authoritatively() {
        use tauri::Manager;
        struct MockTransport(std::sync::atomic::AtomicU64);
        impl DaemonReclaimTransport for MockTransport {
            fn reclaim_daemon_broker<'a>(
                &'a self,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>,
            > {
                Box::pin(
                    async move { Ok(self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) },
                )
            }
        }

        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let transport: Arc<dyn DaemonReclaimTransport> =
            Arc::new(MockTransport(std::sync::atomic::AtomicU64::new(77)));
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);
        app.manage(transport);

        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert_eq!(
            res.unwrap(),
            77,
            "Must return epoch from registered DaemonReclaimTransport"
        );
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn browser_cookie_header_from_session_cookies() {
        use ferryx_browser_host::ipc_browser_pure::cookie_header_from_cookies;

        // Row 12 security fix (audit D-6). RED mutation: make
        // `cookie_header_from_cookies` skip cookies whose `http_only()` is
        // `Some(true)` — the assertion below fails, because the login session
        // cookie is exactly the HttpOnly cookie `document.cookie` never exposed.
        let mut session = tauri::webview::Cookie::new("session", "abc123");
        session.set_http_only(true);
        session.set_secure(true);
        let plain = tauri::webview::Cookie::new("theme", "dark");
        assert_eq!(
            cookie_header_from_cookies(&[session, plain]).as_deref(),
            Some("session=abc123; theme=dark")
        );

        // RED mutation: drop the emptiness guard so the builder always returns
        // `Some(..)` — this assertion then sees `Some("")` instead of `None` and
        // the download path would send an empty `Cookie:` header.
        assert_eq!(cookie_header_from_cookies(&[]), None);
    }
}
