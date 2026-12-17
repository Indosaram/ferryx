//! The Chromium engine's install state as the UI sees it: typed install errors, rollback, and
//! the notice a tab gets when it had to open on the system webview instead.

use crate::browser::engine_install::{self, EngineFallbackNotice, InstallError};
use crate::browser::{BrowserEngine, BrowserManager, BrowserState, CreateBrowserRequest};
use crate::ipc::error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

/// Emitted with an [`EngineFallbackNotice`] when a tab opens on the system webview because the
/// Chromium engine failed.
pub const BROWSER_ENGINE_FALLBACK_EVENT: &str = "browser_engine_fallback";

/// `BROWSER_ENGINE_INSTALL_FAILED` with the typed reason in `details`, except where an existing
/// code says it better (no build for this platform).
pub fn install_error(error: InstallError) -> IpcError {
    let code = match error {
        InstallError::Unsupported { .. } => IpcErrorCode::UnsupportedCapability,
        _ => IpcErrorCode::BrowserEngineInstallFailed,
    };
    let details = serde_json::to_value(&error).unwrap_or(serde_json::Value::Null);
    IpcError::new(code, error.to_string()).with_details(details)
}

/// Re-opens a tab the engine failed to open as a system-webview tab, and records why for its
/// pane. macOS WebKit cannot hold a named profile, so such a tab keeps the engine's error.
pub fn fall_back_to_system_webview<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: &CreateBrowserRequest,
    browser_id: &str,
    error: IpcError,
) -> Result<BrowserState, IpcError> {
    if cfg!(target_os = "macos")
        && request
            .profile
            .as_ref()
            .is_some_and(|profile| profile.is_named())
    {
        return Err(error);
    }
    tracing::warn!(
        browser_id,
        "Chromium engine failed, using the system webview: {}",
        error.message
    );
    let state = match manager.get_state(browser_id) {
        Ok(state) => state,
        Err(_) => {
            let state = manager.register_session(CreateBrowserRequest {
                browser_id: Some(browser_id.to_string()),
                ..request.clone()
            })?;
            crate::ipc::browser::record_session_created(&state.browser_id);
            state
        }
    };
    let state = manager.set_engine(&state.browser_id, BrowserEngine::System)?;
    let notice = engine_install::record_fallback(&state.browser_id, &error.message);
    let _ = app.emit(BROWSER_ENGINE_FALLBACK_EVENT, notice);
    Ok(state)
}

/// The fallback notice of a tab, once: the pane asks when it mounts, in case the event fired
/// before it listened.
#[tauri::command]
pub async fn cmd_browser_engine_take_fallback(
    browser_id: String,
) -> Result<Option<EngineFallbackNotice>, IpcError> {
    Ok(engine_install::take_fallback(&browser_id))
}

/// "Open this page in the system engine" (the codec fallback bar): keeps the system engine for
/// the page's site and closes the tab's Chromium session. Returns the page's URL; the pane then
/// opens the same tab id again, which the kept choice puts on the system webview.
#[tauri::command]
pub async fn cmd_browser_open_in_system_engine<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<String, IpcError> {
    switch_engine(
        &app,
        manager.inner(),
        &browser_id,
        BrowserEngine::System,
        EngineSwitchScope::Site,
    )
    .await
}

/// How far a manual engine switch reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EngineSwitchScope {
    /// Only this tab, for the rest of the run.
    Tab,
    /// Every tab of the page's site, kept on disk (the Settings site-engines list).
    Site,
}

/// What the pane's engine menu shows for a tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabEngineChoice {
    /// The engine drawing the tab now.
    pub engine: BrowserEngine,
    /// A popup always stays on the system engine (its opener link lives there).
    pub popup: bool,
    /// The page's site key (its host), absent for a non-http(s) page.
    pub site: Option<String>,
    /// The engine kept for that site, if any.
    pub site_engine: Option<BrowserEngine>,
    /// The engine chosen for this tab alone, if any.
    pub tab_engine: Option<BrowserEngine>,
}

/// Why a switch of a tab on `current` to `target` is refused, if it is.
fn switch_refusal(
    current: BrowserEngine,
    target: BrowserEngine,
    popup: bool,
    named_profile_on_macos: bool,
) -> Option<IpcError> {
    let reason = match target {
        _ if target == current => match current {
            BrowserEngine::System => "the tab already uses the system engine",
            BrowserEngine::Chromium => "the tab already uses the Chromium engine",
        },
        BrowserEngine::Chromium if popup => "a popup stays on the system engine",
        BrowserEngine::System if named_profile_on_macos => {
            "a named profile on macOS needs the Chromium engine"
        }
        BrowserEngine::Chromium | BrowserEngine::System => return None,
    };
    Some(IpcError::new(IpcErrorCode::InvalidArgument, reason))
}

/// Keeps `engine` for the tab (or its site) and closes its session; resolves to the page URL.
/// The pane then opens the same tab id again, which the kept choice puts on `engine`.
async fn switch_engine<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    engine: BrowserEngine,
    scope: EngineSwitchScope,
) -> Result<String, IpcError> {
    use crate::browser::codec_fallback::{set_site_engine, set_tab_engine};
    let state = manager.get_state(browser_id)?;
    let popup = crate::browser::popup::lookup(browser_id).is_some();
    let named_on_macos = cfg!(target_os = "macos") && state.profile_id.is_named();
    if let Some(refusal) = switch_refusal(state.engine, engine, popup, named_on_macos) {
        return Err(refusal);
    }
    match scope {
        EngineSwitchScope::Tab => set_tab_engine(browser_id, Some(engine)),
        EngineSwitchScope::Site => {
            set_site_engine(app, &state.url, Some(engine)).await?;
            // A tab-only choice outranks the site's; the site choice must take effect here too.
            set_tab_engine(browser_id, None);
        }
    }
    crate::ipc::browser::close_browser_session(app, manager, browser_id, None).await?;
    Ok(state.url)
}

/// The pane's engine menu: which engine draws the tab and which choices apply to it.
#[tauri::command]
pub async fn cmd_browser_tab_engine_choice<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<TabEngineChoice, IpcError> {
    use crate::browser::codec_fallback::{site_engine, site_key, tab_engine};
    let state = manager.get_state(&browser_id)?;
    Ok(TabEngineChoice {
        engine: state.engine,
        popup: crate::browser::popup::lookup(&browser_id).is_some(),
        site: site_key(&state.url),
        site_engine: site_engine(&app, &state.url).await,
        tab_engine: tab_engine(&browser_id),
    })
}

/// Moves a tab (or every tab of its site) to `engine`: the pane's engine menu. Resolves to the
/// page URL; the pane reopens the same tab id, now on `engine`. A popup cannot move to Chromium.
#[tauri::command]
pub async fn cmd_browser_switch_engine<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: tauri::State<'_, Arc<BrowserManager>>,
    browser_id: String,
    engine: BrowserEngine,
    scope: EngineSwitchScope,
) -> Result<String, IpcError> {
    switch_engine(&app, manager.inner(), &browser_id, engine, scope).await
}

/// Keeps `engine` for `url`'s site (the Settings site-engines list's add and change). Open tabs
/// keep their engine until they are reopened.
#[tauri::command]
pub async fn cmd_browser_site_engine_set<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
    engine: BrowserEngine,
) -> Result<(), IpcError> {
    crate::browser::codec_fallback::set_site_engine(&app, &url, Some(engine)).await
}

/// The codec-pinned per-site engine choices for Settings to list: `(host, engine)` pairs.
#[tauri::command]
pub async fn cmd_browser_site_engines_list<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<(String, BrowserEngine)>, IpcError> {
    crate::browser::codec_fallback::site_engines(&app).await
}

/// Forgets a site's pinned engine (the Settings list's remove): the next tab for it opens on
/// the default engine again, which is Chromium once that engine is installed.
#[tauri::command]
pub async fn cmd_browser_site_engine_forget<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
) -> Result<(), IpcError> {
    crate::browser::codec_fallback::set_site_engine(&app, &url, None).await
}

/// Asks the on-demand manifest (the upgrade channel beside the bundled engine) whether it offers
/// an engine other than the active one. Only this explicit check reaches the network; the
/// install itself is `cmd_browser_engine_install`.
#[tauri::command]
pub async fn cmd_browser_engine_check_update<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::UpdateCheck, IpcError> {
    let data_dir = crate::ipc::browser::engine_data_dir(&app)?;
    let installed = crate::ipc::run_blocking(move || {
        let status = engine_install::status(&data_dir, crate::ipc::browser::ENGINE_EXECUTABLE);
        Ok(match status {
            engine_install::EngineStatus::Installed { version, .. } => Some(version),
            _ => None,
        })
    })
    .await?;
    engine_install::check_update(installed.as_deref())
        .await
        .map_err(install_error)
}

/// Makes the previously installed engine active again. New tabs (and engines started after
/// their profile's last tab closed) use it.
#[tauri::command]
pub async fn cmd_browser_engine_rollback<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::EngineStatus, IpcError> {
    let data_dir = crate::ipc::browser::engine_data_dir(&app)?;
    let inactive = crate::ipc::browser::engine_inactive_reason(&app);
    crate::ipc::run_blocking(move || {
        let _guard = engine_install::InstallGuard::acquire().map_err(install_error)?;
        let status = engine_install::rollback(&data_dir, crate::ipc::browser::ENGINE_EXECUTABLE)
            .map_err(install_error)?;
        Ok(engine_install::mark_inactive(status, inactive))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_errors_carry_their_reason_in_details() {
        let error = install_error(InstallError::BadSignature);
        assert_eq!(error.code, IpcErrorCode::BrowserEngineInstallFailed);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "reason": "badSignature" }))
        );
        let error = install_error(InstallError::DiskFull {
            detail: "no space".into(),
        });
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "reason": "diskFull", "detail": "no space" }))
        );
        let error = install_error(InstallError::Unsupported {
            platform: "linux".into(),
        });
        assert_eq!(error.code, IpcErrorCode::UnsupportedCapability);
    }

    #[test]
    fn a_popup_cannot_be_switched_to_chromium() {
        let refusal = switch_refusal(BrowserEngine::System, BrowserEngine::Chromium, true, false)
            .expect("refused");
        assert_eq!(refusal.code, IpcErrorCode::InvalidArgument);
        // The same switch on an ordinary tab goes through.
        assert!(
            switch_refusal(BrowserEngine::System, BrowserEngine::Chromium, false, false).is_none()
        );
    }

    #[test]
    fn a_tab_switches_both_ways_but_never_to_its_own_engine() {
        use BrowserEngine::{Chromium, System};
        assert!(switch_refusal(Chromium, System, false, false).is_none());
        assert!(switch_refusal(System, Chromium, false, false).is_none());
        // A popup may still leave Chromium (it never should be there, but the way out stays open).
        assert!(switch_refusal(Chromium, System, true, false).is_none());
        assert!(switch_refusal(Chromium, Chromium, false, false).is_some());
        assert!(switch_refusal(System, System, false, false).is_some());
        assert!(
            switch_refusal(Chromium, System, false, true).is_some(),
            "a macOS named profile has no system-engine store"
        );
    }

    #[test]
    fn a_switch_scope_reads_from_the_ui_names() {
        assert_eq!(
            serde_json::from_value::<EngineSwitchScope>(serde_json::json!("tab")).ok(),
            Some(EngineSwitchScope::Tab)
        );
        assert_eq!(
            serde_json::from_value::<EngineSwitchScope>(serde_json::json!("site")).ok(),
            Some(EngineSwitchScope::Site)
        );
    }

    #[test]
    fn a_failed_engine_tab_reopens_on_the_system_webview_with_a_notice() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let request = CreateBrowserRequest {
            browser_id: None,
            workspace_id: Some("ws".into()),
            worktree_path: None,
            url: "https://example.com/".into(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: Some(false),
        };
        let failure = IpcError::new(IpcErrorCode::BrowserCreateFailed, "engine did not start");
        let state =
            fall_back_to_system_webview(app.handle(), &manager, &request, "tab-fallback", failure)
                .expect("fallback");
        assert_eq!(state.browser_id, "tab-fallback");
        assert_eq!(state.engine, BrowserEngine::System);
        assert_eq!(
            manager.get_state("tab-fallback").map(|state| state.engine),
            Ok(BrowserEngine::System)
        );
        assert_eq!(
            engine_install::take_fallback("tab-fallback").map(|notice| notice.message),
            Some("engine did not start".into())
        );
    }
}
