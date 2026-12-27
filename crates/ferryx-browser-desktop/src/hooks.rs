//! Process-wide callbacks bridging `ferryx-browser-desktop` to desktop app-shell services
//! owned by `ferryx` (`src-tauri`) without introducing crate cycles.
//!
//! Registered once by `src-tauri/src/browser/desktop_hooks.rs`. When unregistered (for example
//! in standalone `ferryx-browser-desktop` unit tests), every hook falls back cleanly.

use std::any::Any;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, OnceLock};

use ferryx_browser::browser::remote_bridge_protocol::BrowserSharingState;
use ferryx_browser::browser::vault::VaultItemSummary;
use ferryx_browser::browser::BrowserError;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use ferryx_browser::browser::BrowserManager;
use ferryx_daemon_client::daemon::client::{DaemonClient, RegisteredLifecycle};
use ferryx_foundation::ipc_error::IpcError;
use parking_lot::Mutex;
use tauri::Manager;
use zeroize::Zeroizing;

/// Event emitted when a browser tab's state changes (matches `ipc_browser`).
pub const BROWSER_STATE_CHANGED_EVENT: &str = "browser_state_changed";

/// Primary Ferryx shell window label (matches `window_registry::PRIMARY_WINDOW_LABEL`).
pub const PRIMARY_WINDOW_LABEL: &str = "main";
/// Prefix for secondary Ferryx shell windows (matches `window_registry::SECONDARY_WINDOW_PREFIX`).
pub const SECONDARY_WINDOW_PREFIX: &str = "ws-";

/// True for windows that host the Ferryx shell: `main` or a `ws-` secondary window.
pub fn is_app_window_label(label: &str) -> bool {
    label == PRIMARY_WINDOW_LABEL || label.starts_with(SECONDARY_WINDOW_PREFIX)
}

/// Boxed `Send` future used across the dynamic hook boundary.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unsanitized pending browser-approval alert passed to the app's notification actor hook.
#[derive(Debug, Clone)]
pub struct BrowserApprovalAlert {
    pub id: String,
    pub title: String,
    pub body: String,
}

/// Result of reclaiming an in-process remote gateway's browser admission lease.
#[derive(Debug, Clone)]
pub struct GatewayReclaimOutcome {
    pub lease_epoch: u64,
    pub sharing_state: Option<BrowserSharingState>,
}

/// Host callbacks owned by `ferryx` (`src-tauri`) and registered once on desktop startup.
pub trait DesktopHooks: Send + Sync {
    /// Forwards pending browser agent approvals to the desktop notification actor.
    fn sync_browser_approvals(&self, app_any: &dyn Any, alerts: &[BrowserApprovalAlert]);

    /// Forwards a browser page notification to the desktop notification actor.
    fn submit_browser_page_notification(
        &self,
        app_any: &dyn Any,
        origin: String,
        title: String,
        body: String,
    );

    /// Resolves the focused desktop app window label from `window_registry`, if any.
    fn focused_window_label(&self, app_any: &dyn Any) -> Option<String>;

    /// Resolves the owning desktop app window label for `session_id` from `window_registry`.
    fn window_for_session_label(&self, app_any: &dyn Any, session_id: &str) -> Option<String>;

    /// Records `window_label` as the owner of `session_id` in `window_registry`.
    fn record_window_owner(&self, app_any: &dyn Any, session_id: &str, window_label: &str);

    /// Releases the recorded window owner of `session_id` in `window_registry`.
    fn release_window_owner(&self, app_any: &dyn Any, session_id: &str);

    /// Executes an authoritative in-process `RemoteGatewayState` / `RemoteGatewayManager`
    /// desktop reclaim, returning `None` when no in-process gateway state is active.
    fn reclaim_remote_gateway(&self, app_any: &dyn Any) -> Option<GatewayReclaimOutcome>;

    /// Builds the synthetic `DragEvent` script that replays an OS file drop inside a system
    /// webview tab (`crate::system_file_drop::file_drop_script`).
    fn file_drop_script(&self, paths: &[String], point: (f64, f64)) -> String;

    /// Reads the in-process `RemoteGatewayManager`'s `browser_service_epoch`, if active.
    fn remote_gateway_browser_service_epoch(&self, app_any: &dyn Any) -> Option<u64>;

    /// Claims the OS-backed single-instance lock for the browser CLI endpoint, returning an opaque
    /// lock guard held for the listener's lifetime, or `Ok(None)` when a live peer holds it.
    fn claim_browser_cli_endpoint(
        &self,
        endpoint_path: &Path,
    ) -> Result<Option<Box<dyn Any + Send>>, BrowserError>;

    /// Verifies that an accepted Unix browser CLI connection comes from the runtime's daemon.
    #[cfg(unix)]
    fn daemon_peer_verified_unix<'a>(
        &'a self,
        stream: &'a tokio::net::UnixStream,
    ) -> BoxFuture<'a, bool>;

    /// Verifies that an accepted Windows loopback TCP browser CLI connection comes from the
    /// runtime's daemon.
    #[cfg(windows)]
    fn daemon_peer_verified_windows<'a>(
        &'a self,
        stream: &'a tokio::net::TcpStream,
    ) -> BoxFuture<'a, bool>;

    /// Resolves the managed `DaemonClient` from the Tauri app state, converted to the
    /// crate-agnostic [`RegisteredLifecycle`] handle.
    fn daemon_client(&self, app_any: &dyn Any) -> Option<Arc<DaemonClient<RegisteredLifecycle>>>;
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

pub(crate) fn submit_browser_page_notification<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    origin: String,
    title: String,
    body: String,
) {
    if let Some(hooks) = HOOKS.get() {
        hooks.submit_browser_page_notification(app, origin, title, body);
    } else {
        tracing::debug!("page notification dropped: desktop hooks unavailable");
    }
}

/// `main`, else the first live app window by label.
pub(crate) fn primary_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<tauri::Window<R>> {
    if let Some(window) = app.get_window(PRIMARY_WINDOW_LABEL) {
        return Some(window);
    }
    let mut windows: Vec<(String, tauri::Window<R>)> = app
        .windows()
        .into_iter()
        .filter(|(label, _)| is_app_window_label(label))
        .collect();
    windows.sort_by(|a, b| a.0.cmp(&b.0));
    windows.into_iter().next().map(|(_, window)| window)
}

#[cfg(target_os = "macos")]
pub(crate) fn focused_window_label<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<String> {
    if let Some(hooks) = HOOKS.get() {
        return hooks.focused_window_label(app);
    }
    focused_window_fallback(app).map(|window| window.label().to_string())
}

fn focused_window_fallback<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<tauri::Window<R>> {
    let mut focused: Vec<(String, tauri::Window<R>)> = app
        .windows()
        .into_iter()
        .filter(|(label, window)| {
            is_app_window_label(label) && matches!(window.is_focused(), Ok(true))
        })
        .collect();
    focused.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some((_, window)) = focused.into_iter().next() {
        return Some(window);
    }
    primary_window(app)
}

pub(crate) fn focused_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<tauri::Window<R>> {
    if let Some(hooks) = HOOKS.get() {
        return hooks
            .focused_window_label(app)
            .and_then(|label| app.get_window(&label));
    }
    focused_window_fallback(app)
}

pub(crate) fn window_for_session<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    session_id: &str,
) -> Option<tauri::Window<R>> {
    if let Some(hooks) = HOOKS.get() {
        return hooks
            .window_for_session_label(app, session_id)
            .and_then(|label| app.get_window(&label));
    }
    primary_window(app)
}

pub(crate) fn record_window_owner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    session_id: &str,
    window_label: &str,
) {
    if let Some(hooks) = HOOKS.get() {
        hooks.record_window_owner(app, session_id, window_label);
    }
}

pub(crate) fn release_window_owner<R: tauri::Runtime>(app: &tauri::AppHandle<R>, session_id: &str) {
    if let Some(hooks) = HOOKS.get() {
        hooks.release_window_owner(app, session_id);
    }
}

pub(crate) fn reclaim_remote_gateway<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<GatewayReclaimOutcome> {
    HOOKS
        .get()
        .and_then(|hooks| hooks.reclaim_remote_gateway(app))
}

pub(crate) fn file_drop_script(paths: &[String], point: (f64, f64)) -> String {
    if let Some(hooks) = HOOKS.get() {
        return hooks.file_drop_script(paths, point);
    }
    // Standalone fallback when no desktop host hook is registered.
    ferryx_browser_host::ipc_browser_pure::fallback_file_drop_script(paths, point)
}

pub(crate) fn remote_gateway_browser_service_epoch<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<u64> {
    HOOKS
        .get()
        .and_then(|hooks| hooks.remote_gateway_browser_service_epoch(app))
}

/// Process-local fallback lock set used only when no host [`DesktopHooks`] are registered
/// (standalone `ferryx-browser-desktop` unit tests).
static FALLBACK_ENDPOINT_LOCKS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

struct FallbackEndpointGuard(PathBuf);

impl Drop for FallbackEndpointGuard {
    fn drop(&mut self) {
        FALLBACK_ENDPOINT_LOCKS.lock().remove(&self.0);
    }
}

pub(crate) fn claim_browser_cli_endpoint(
    endpoint_path: &Path,
) -> Result<Option<Box<dyn Any + Send>>, BrowserError> {
    if let Some(hooks) = HOOKS.get() {
        return hooks.claim_browser_cli_endpoint(endpoint_path);
    }
    let lock_path = ferryx_browser_host::browser_cli::endpoint_lock_path(endpoint_path);
    let mut held = FALLBACK_ENDPOINT_LOCKS.lock();
    if held.insert(lock_path.clone()) {
        Ok(Some(Box::new(FallbackEndpointGuard(lock_path))))
    } else {
        Ok(None)
    }
}

#[cfg(unix)]
pub(crate) async fn daemon_peer_verified_unix(stream: &tokio::net::UnixStream) -> bool {
    match HOOKS.get() {
        Some(hooks) => hooks.daemon_peer_verified_unix(stream).await,
        None => false,
    }
}

#[cfg(windows)]
pub(crate) async fn daemon_peer_verified_windows(stream: &tokio::net::TcpStream) -> bool {
    match HOOKS.get() {
        Some(hooks) => hooks.daemon_peer_verified_windows(stream).await,
        None => false,
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn daemon_peer_verified_other(_stream: &tokio::net::TcpStream) -> bool {
    false
}

pub(crate) fn daemon_client<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<Arc<DaemonClient<RegisteredLifecycle>>> {
    if let Some(hooks) = HOOKS.get() {
        return hooks.daemon_client(app);
    }
    app.try_state::<Arc<DaemonClient<RegisteredLifecycle>>>()
        .map(|state| Arc::clone(state.inner()))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn note_user_page_focused<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &BrowserManager,
    window_label: Option<&str>,
    browser_id: &str,
) {
    crate::ipc_browser::note_user_page_focused(app, manager, window_label, browser_id);
}

pub(crate) async fn eval_webview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    crate::ipc_browser::eval_webview(webview, script).await
}

pub(crate) async fn vault_matches<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: String,
) -> Result<Vec<VaultItemSummary>, IpcError> {
    crate::ipc_browser_vault::with_store(app, move |store, _| Ok(store.matches(&url))).await
}

pub(crate) async fn vault_request_fill_lease<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    item_id: String,
    origin: String,
    principal: String,
) -> Result<String, IpcError> {
    crate::ipc_browser_vault::with_store(app, move |store, _| {
        store.request_fill_lease(&item_id, &origin, &principal)
    })
    .await
}

pub(crate) async fn vault_fill_script<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    item_id: String,
    lease_id: String,
    expected_origin: String,
    url: String,
) -> Result<Zeroizing<String>, IpcError> {
    crate::ipc_browser_vault::with_store(app, move |store, _| {
        let credential = store.leased_credential(&item_id, &lease_id, &expected_origin)?;
        if !crate::browser::vault::credential_origin_matches(credential.origin.as_str(), &url) {
            return Err(crate::browser::vault::VaultError::InvalidArgument(
                "credential origin changed".into(),
            ));
        }
        crate::browser::vault::fill_for_page(&credential, &url)
    })
    .await
}
