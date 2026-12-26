//! Process-wide callbacks bridging `ferryx-browser-desktop` to desktop app-shell services
//! owned by `ferryx` (`src-tauri`) without introducing crate cycles.
//!
//! Registered once by `src-tauri/src/browser/desktop_hooks.rs`. When unregistered (for example
//! in standalone `ferryx-browser-desktop` unit tests), every hook falls back cleanly.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use ferryx_browser::browser::vault::VaultItemSummary;
use ferryx_browser::browser::{BrowserError, BrowserManager};
use ferryx_foundation::ipc_error::IpcError;
use zeroize::Zeroizing;

/// Event emitted when a browser tab's state changes (matches `ipc::browser`).
pub const BROWSER_STATE_CHANGED_EVENT: &str = "browser_state_changed";

/// Boxed `Send` future used across the dynamic hook boundary.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unsanitized pending browser-approval alert passed to the app's notification actor hook.
#[derive(Debug, Clone)]
pub struct BrowserApprovalAlert {
    pub id: String,
    pub title: String,
    pub body: String,
}

/// Host callbacks owned by `ferryx` (`src-tauri`) and registered once on desktop startup.
pub trait DesktopHooks: Send + Sync {
    /// Forwards pending browser agent approvals to the desktop notification actor.
    fn sync_browser_approvals(&self, app_any: &dyn Any, alerts: &[BrowserApprovalAlert]);

    /// Resolves the focused desktop app window label from `window_registry`, if any.
    fn focused_window_label(&self, app_any: &dyn Any) -> Option<String>;

    /// Routes native guest webview focus changes through `ipc::browser::note_user_page_focused`.
    fn note_user_page_focused(
        &self,
        app_any: &dyn Any,
        manager: &BrowserManager,
        window_label: Option<&str>,
        browser_id: &str,
    );

    /// Evaluates a page-world script via `ipc::browser::eval_webview` so open JS dialogs report
    /// `BrowserError::DialogBlocking` on timeout. Returns `None` if the runtime is not handled.
    fn eval_webview(
        &self,
        webview_any: Box<dyn Any + Send>,
        script: String,
    ) -> Option<BoxFuture<'static, Result<String, BrowserError>>>;

    /// Matches saved browser vault logins for `url` via the app's shared vault store.
    fn vault_matches(
        &self,
        app_any: Box<dyn Any + Send>,
        url: String,
    ) -> BoxFuture<'static, Result<Vec<VaultItemSummary>, IpcError>>;

    /// Requests a broker-authorized fill lease from the app's shared vault store.
    fn vault_request_fill_lease(
        &self,
        app_any: Box<dyn Any + Send>,
        item_id: String,
        origin: String,
        principal: String,
    ) -> BoxFuture<'static, Result<String, IpcError>>;

    /// Reads the leased credential and builds the isolated-world fill script.
    fn vault_fill_script(
        &self,
        app_any: Box<dyn Any + Send>,
        item_id: String,
        lease_id: String,
        expected_origin: String,
        url: String,
    ) -> BoxFuture<'static, Result<Zeroizing<String>, IpcError>>;
}

static HOOKS: OnceLock<&'static dyn DesktopHooks> = OnceLock::new();

/// Registers the process-wide desktop hooks once. Later calls are no-ops.
pub fn register_desktop_hooks(hooks: &'static dyn DesktopHooks) {
    let _ = HOOKS.set(hooks);
}

pub(crate) fn sync_browser_approvals<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    alerts: &[BrowserApprovalAlert],
) {
    if let Some(hooks) = HOOKS.get() {
        hooks.sync_browser_approvals(app, alerts);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn focused_window_label<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<String> {
    HOOKS
        .get()
        .and_then(|hooks| hooks.focused_window_label(app))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn note_user_page_focused<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &BrowserManager,
    window_label: Option<&str>,
    browser_id: &str,
) {
    if let Some(hooks) = HOOKS.get() {
        hooks.note_user_page_focused(app, manager, window_label, browser_id);
        return;
    }
    let _ = (app, manager.record_user_page_focus(window_label, browser_id));
}

pub(crate) async fn eval_webview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    if let Some(hooks) = HOOKS.get() {
        let label_clone = webview.clone();
        if let Some(fut) = hooks.eval_webview(Box::new(label_clone), script.clone()) {
            return fut.await;
        }
    }
    // Standalone fallback when no desktop host hook is registered (e.g. unit tests).
    crate::browser::webview_ready::wait(
        webview.label(),
        crate::browser::bridge::EVAL_READY_TIMEOUT,
    )
    .await;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let sender = Arc::new(std::sync::Mutex::new(Some(sender)));
    webview
        .eval_with_callback(script, move |result| {
            if let Some(sender) = sender.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = sender.send(result);
            }
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| BrowserError::AutomationFailed("webview evaluation timed out".into()))?
        .map_err(|_| BrowserError::AutomationFailed("webview evaluation was cancelled".into()))
}

pub(crate) async fn vault_matches<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: String,
) -> Result<Vec<VaultItemSummary>, IpcError> {
    let Some(hooks) = HOOKS.get() else {
        return Err(IpcError::internal("desktop vault bridge is not registered"));
    };
    hooks.vault_matches(Box::new(app.clone()), url).await
}

pub(crate) async fn vault_request_fill_lease<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    item_id: String,
    origin: String,
    principal: String,
) -> Result<String, IpcError> {
    let Some(hooks) = HOOKS.get() else {
        return Err(IpcError::internal("desktop vault bridge is not registered"));
    };
    hooks
        .vault_request_fill_lease(Box::new(app.clone()), item_id, origin, principal)
        .await
}

pub(crate) async fn vault_fill_script<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    item_id: String,
    lease_id: String,
    expected_origin: String,
    url: String,
) -> Result<Zeroizing<String>, IpcError> {
    let Some(hooks) = HOOKS.get() else {
        return Err(IpcError::internal("desktop vault bridge is not registered"));
    };
    hooks
        .vault_fill_script(
            Box::new(app.clone()),
            item_id,
            lease_id,
            expected_origin,
            url,
        )
        .await
}
