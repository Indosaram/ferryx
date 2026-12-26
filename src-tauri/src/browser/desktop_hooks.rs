//! Registers desktop app-shell callbacks into `ferryx-browser-desktop`.
//!
//! Bridges `DesktopNotificationActor`, `window_registry::focused_window`,
//! `ipc::browser::{note_user_page_focused, eval_webview}`, and `ipc::browser_vault::with_store`
//! without creating crate cycles between `ferryx` and `ferryx-browser-desktop`.

use std::any::Any;
use std::sync::Once;

use ferryx_browser::browser::vault::VaultItemSummary;
use ferryx_browser::browser::{BrowserError, BrowserManager};
use ferryx_browser_desktop::hooks::{BoxFuture, BrowserApprovalAlert, DesktopHooks};
use ferryx_foundation::ipc_error::IpcError;
use zeroize::Zeroizing;

fn sync_approvals_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    alerts: &[BrowserApprovalAlert],
) {
    if let Some(actor) =
        tauri::Manager::try_state::<crate::notification::DesktopNotificationActor>(app)
    {
        use crate::notification::actor::BrowserApprovalAlert as ActorAlert;
        use crate::notification::{sanitize_text, truncate_text, MAX_BODY_LEN, MAX_TITLE_LEN};

        let sanitized: Vec<ActorAlert> = alerts
            .iter()
            .map(|alert| ActorAlert {
                id: alert.id.clone(),
                title: truncate_text(&sanitize_text(&alert.title), MAX_TITLE_LEN),
                body: truncate_text(&sanitize_text(&alert.body), MAX_BODY_LEN),
            })
            .collect();
        actor.sync_browser_approvals(&sanitized);
    }
}

fn vault_matches_for<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    url: String,
) -> BoxFuture<'static, Result<Vec<VaultItemSummary>, IpcError>> {
    Box::pin(async move {
        crate::ipc::browser_vault::with_store(&app, move |store, _| Ok(store.matches(&url))).await
    })
}

fn vault_request_fill_lease_for<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    item_id: String,
    origin: String,
    principal: String,
) -> BoxFuture<'static, Result<String, IpcError>> {
    Box::pin(async move {
        crate::ipc::browser_vault::with_store(&app, move |store, _| {
            store.request_fill_lease(&item_id, &origin, &principal)
        })
        .await
    })
}

fn vault_fill_script_for<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    item_id: String,
    lease_id: String,
    expected_origin: String,
    url: String,
) -> BoxFuture<'static, Result<Zeroizing<String>, IpcError>> {
    Box::pin(async move {
        crate::ipc::browser_vault::with_store(&app, move |store, _| {
            let credential = store.leased_credential(&item_id, &lease_id, &expected_origin)?;
            if !crate::browser::vault::credential_origin_matches(credential.origin.as_str(), &url) {
                return Err(crate::browser::vault::VaultError::InvalidArgument(
                    "credential origin changed".into(),
                ));
            }
            crate::browser::vault::fill_for_page(&credential, &url)
        })
        .await
    })
}

struct FerryxDesktopHooks;

impl DesktopHooks for FerryxDesktopHooks {
    fn sync_browser_approvals(&self, app_any: &dyn Any, alerts: &[BrowserApprovalAlert]) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            sync_approvals_for(app, alerts);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            sync_approvals_for(app, alerts);
        }
    }

    fn focused_window_label(&self, app_any: &dyn Any) -> Option<String> {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return crate::window_registry::focused_window(app)
                .map(|window| window.label().to_string());
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return crate::window_registry::focused_window(app)
                .map(|window| window.label().to_string());
        }
        None
    }

    fn note_user_page_focused(
        &self,
        app_any: &dyn Any,
        manager: &BrowserManager,
        window_label: Option<&str>,
        browser_id: &str,
    ) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            crate::ipc::browser::note_user_page_focused(app, manager, window_label, browser_id);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            crate::ipc::browser::note_user_page_focused(app, manager, window_label, browser_id);
        }
    }

    fn eval_webview(
        &self,
        webview_any: Box<dyn Any + Send>,
        script: String,
    ) -> Option<BoxFuture<'static, Result<String, BrowserError>>> {
        match webview_any.downcast::<tauri::Webview<tauri::Wry>>() {
            Ok(webview) => Some(Box::pin(async move {
                crate::ipc::browser::eval_webview(*webview, script).await
            })),
            Err(other) => {
                #[cfg(test)]
                if let Ok(webview) = other.downcast::<tauri::Webview<tauri::test::MockRuntime>>() {
                    return Some(Box::pin(async move {
                        crate::ipc::browser::eval_webview(*webview, script).await
                    }));
                }
                #[cfg(not(test))]
                let _ = other;
                None
            }
        }
    }

    fn vault_matches(
        &self,
        app_any: Box<dyn Any + Send>,
        url: String,
    ) -> BoxFuture<'static, Result<Vec<VaultItemSummary>, IpcError>> {
        match app_any.downcast::<tauri::AppHandle<tauri::Wry>>() {
            Ok(app) => vault_matches_for(*app, url),
            Err(other) => {
                #[cfg(test)]
                if let Ok(app) = other.downcast::<tauri::AppHandle<tauri::test::MockRuntime>>() {
                    return vault_matches_for(*app, url);
                }
                #[cfg(not(test))]
                let _ = other;
                Box::pin(async { Err(IpcError::internal("unsupported desktop runtime")) })
            }
        }
    }

    fn vault_request_fill_lease(
        &self,
        app_any: Box<dyn Any + Send>,
        item_id: String,
        origin: String,
        principal: String,
    ) -> BoxFuture<'static, Result<String, IpcError>> {
        match app_any.downcast::<tauri::AppHandle<tauri::Wry>>() {
            Ok(app) => vault_request_fill_lease_for(*app, item_id, origin, principal),
            Err(other) => {
                #[cfg(test)]
                if let Ok(app) = other.downcast::<tauri::AppHandle<tauri::test::MockRuntime>>() {
                    return vault_request_fill_lease_for(*app, item_id, origin, principal);
                }
                #[cfg(not(test))]
                let _ = other;
                Box::pin(async { Err(IpcError::internal("unsupported desktop runtime")) })
            }
        }
    }

    fn vault_fill_script(
        &self,
        app_any: Box<dyn Any + Send>,
        item_id: String,
        lease_id: String,
        expected_origin: String,
        url: String,
    ) -> BoxFuture<'static, Result<Zeroizing<String>, IpcError>> {
        match app_any.downcast::<tauri::AppHandle<tauri::Wry>>() {
            Ok(app) => vault_fill_script_for(*app, item_id, lease_id, expected_origin, url),
            Err(other) => {
                #[cfg(test)]
                if let Ok(app) = other.downcast::<tauri::AppHandle<tauri::test::MockRuntime>>() {
                    return vault_fill_script_for(*app, item_id, lease_id, expected_origin, url);
                }
                #[cfg(not(test))]
                let _ = other;
                Box::pin(async { Err(IpcError::internal("unsupported desktop runtime")) })
            }
        }
    }
}

static HOST_HOOKS: FerryxDesktopHooks = FerryxDesktopHooks;
static INSTALLED: Once = Once::new();

/// Ensures the desktop app-shell callbacks are registered with `ferryx-browser-desktop`.
pub(crate) fn ensure_installed() {
    INSTALLED.call_once(|| {
        ferryx_browser_desktop::hooks::register_desktop_hooks(&HOST_HOOKS);
    });
}
