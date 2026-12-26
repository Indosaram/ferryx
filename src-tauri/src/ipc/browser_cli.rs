//! Thin Tauri command & server adapter for the browser CLI endpoint.
//!
//! Pure wire types, validation helpers, and UDS/TCP client functions live in
//! `ferryx_browser_host::browser_cli`; desktop Tauri server & dispatch live in
//! `ferryx_browser_desktop::ipc_browser_cli`; daemon lock & peer verification live in
//! `ferryx_daemon::daemon::browser_cli_endpoint`.

pub use ferryx_browser_host::browser_cli::*;

#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::ipc_browser_cli::{
    browser_read_content, browser_text_snapshot, lease_suspended_tab,
};

#[cfg(feature = "desktop")]
pub async fn execute_remote_operation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &std::sync::Arc<crate::browser::BrowserManager>,
    op: RemoteBrowserOperation,
) -> Result<serde_json::Value, crate::ipc::error::IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_cli::execute_remote_operation(app, manager, op).await
}

#[cfg(feature = "desktop")]
pub fn start_browser_cli_server<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    manager: std::sync::Arc<crate::browser::BrowserManager>,
) -> Result<BrowserCliServerStart, crate::browser::BrowserError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_cli::start_browser_cli_server(app, manager)
}

/// Test seam: serves the browser CLI endpoint at `path` (a socket on Unix, a port file elsewhere).
#[cfg(all(test, feature = "desktop"))]
pub(crate) fn start_browser_cli_server_for_test<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    manager: std::sync::Arc<crate::browser::BrowserManager>,
    path: &std::path::Path,
) -> Result<BrowserCliServerStart, crate::browser::BrowserError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_cli::start_browser_cli_server_for_test(app, manager, path)
}

/// The reader view: the tab's main content distilled to markdown on-device by the same observe.js
/// `read` the agent uses (nothing leaves the machine). It is the user's own action on their own
/// tab, so no agent grant applies; like every read it runs without focusing or showing the tab
/// and never changes the page. A page with no article comes back with `distilled: false`.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_reader_read<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    manager: tauri::State<'_, std::sync::Arc<crate::browser::BrowserManager>>,
    browser_id: String,
) -> Result<crate::browser::agent::observe::ReadResult, crate::ipc::error::IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_cli::cmd_browser_reader_read(app, manager, browser_id).await
}
