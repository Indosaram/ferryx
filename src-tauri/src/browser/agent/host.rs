//! Host abstraction decoupling the browser agent service, controller sub-protocol and local
//! browser CLI server from `tauri::AppHandle`.
//!
//! Three implementations live in this codebase:
//! - [`DesktopBrowserAgentHost`] (`#[cfg(feature = "desktop")]`): wraps `tauri::AppHandle` and
//!   `Arc<BrowserManager>` for the desktop GUI process.
//! - [`super::daemon_host::DaemonBrowserAgentHost`] (`#[cfg(all(feature = "desktop", any(target_os = "windows", target_os = "macos", target_os = "linux")))]`):
//!   backed by `HeadlessBrowserBackend` and the Chromium engine's private CDP pipe.
//! - [`NoEngineBrowserAgentHost`]: used when the daemon is built without `desktop` (no Chromium
//!   engine compiled in); still serves the local endpoint and answers typed
//!   [`BROWSER_ENGINE_NOT_IN_BUILD`] for engine/page operations.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use super::authority::PendingApproval;
use super::limits::AutomationLimit;
use super::protocol::BROWSER_ENGINE_NOT_IN_BUILD;
use crate::browser::{BrowserError, BrowserSessionSummary};
use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Callback receiving host-directed events (`event_name`, JSON payload).
pub type EventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// Resolved live tab metadata returned by [`BrowserAgentHost::resolve_tab`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTab {
    pub browser_id: String,
    pub url: String,
    pub webview_label: String,
    pub generation: u64,
    pub is_private: bool,
}

/// Typed `UNSUPPORTED` error with `details: { "reason": "headless" }` for operations that require
/// a visible desktop window (`focus`, `native_input`, `tab_activate`, etc.).
pub fn headless_unsupported_error() -> IpcError {
    IpcError::from(BrowserError::AutomationUnsupported(
        AutomationLimit::Headless,
    ))
}

/// Typed `BROWSER_ENGINE_NOT_IN_BUILD` error returned by a daemon binary compiled without the
/// `desktop` feature (and therefore without the Chromium engine).
pub fn engine_not_in_build_error() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(BROWSER_ENGINE_NOT_IN_BUILD.into()),
        "this daemon binary was built without the Chromium browser engine (compile with the `desktop` feature)",
    )
}

/// Wire error response for [`headless_unsupported_error`].
pub fn headless_unsupported_response() -> BrowserCliResponse {
    error_to_cli_response(headless_unsupported_error())
}

/// Wire error response for [`engine_not_in_build_error`].
pub fn engine_not_in_build_response() -> BrowserCliResponse {
    error_to_cli_response(engine_not_in_build_error())
}

pub(crate) fn error_to_cli_response(error: IpcError) -> BrowserCliResponse {
    let code = serde_json::to_value(&error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", error.code));
    BrowserCliResponse::Error {
        code,
        message: error.message,
        details: error.details,
    }
}

/// Host seam sitting between `agent::service`, `agent::wire`, `ipc::browser_cli` and the
/// concrete runtime (Tauri desktop app vs. headless daemon).
pub trait BrowserAgentHost: Send + Sync + 'static {
    /// Emits a host event (`browser_agent_approvals_changed`, `browser-agent:help-requested`, …).
    fn emit_event(&self, event: &str, payload: serde_json::Value);

    /// Delivers the current pending approval list to host notification / UI surfaces.
    fn on_approvals_changed(&self, pending: &[PendingApproval]) {
        let payload =
            serde_json::to_value(pending).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));
        self.emit_event(super::service::BROWSER_AGENT_APPROVALS_EVENT, payload);
    }

    /// Resolves a live browser tab by id.
    fn resolve_tab(&self, browser_id: &str) -> Option<ResolvedTab>;

    /// Lists live tabs currently open in this host (used for index resolution and filtering).
    fn list_tabs(&self) -> Vec<BrowserSessionSummary>;

    /// Looks up the current URL of `browser_id` (`None` when the tab does not exist).
    fn tab_url(&self, browser_id: &str) -> Option<String> {
        self.resolve_tab(browser_id).map(|tab| tab.url)
    }

    /// Data directory (`<data>`) holding `<data>/browser/agent-authority.json`.
    /// `None` disables on-disk persistence (used in isolated unit tests).
    fn data_dir(&self) -> Option<PathBuf>;

    /// Whether this host runs headless without a desktop window.
    fn is_headless(&self) -> bool {
        false
    }

    /// Runs an already-admitted [`BrowserCliRequest`] on this host (inside `ADMITTED_CONTROLLER`
    /// and `ACT_FENCE` task-locals when applicable).
    fn run_tool<'a>(&'a self, request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse>;

    /// Serves a framed `RemoteAttach` loop after `RemoteAttached` was sent. Only desktop hosts
    /// accept `RemoteAttach`; headless hosts never enter this loop.
    fn run_framed_ipc<'a>(
        &'a self,
        _reader: &'a mut (dyn tokio::io::AsyncRead + Unpin + Send),
        _writer: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    ) -> HostFuture<'a, Result<(), BrowserError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Desktop implementation backed by `tauri::AppHandle` and `BrowserManager`.
#[cfg(feature = "desktop")]
pub struct DesktopBrowserAgentHost<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    manager: Arc<crate::browser::BrowserManager>,
    data_dir: Option<PathBuf>,
}

#[cfg(feature = "desktop")]
impl<R: tauri::Runtime> DesktopBrowserAgentHost<R> {
    pub fn new(app: tauri::AppHandle<R>, manager: Arc<crate::browser::BrowserManager>) -> Self {
        Self {
            app,
            manager,
            data_dir: super::service::production_data_dir(),
        }
    }

    pub fn with_data_dir(
        app: tauri::AppHandle<R>,
        manager: Arc<crate::browser::BrowserManager>,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            app,
            manager,
            data_dir,
        }
    }

    pub fn app(&self) -> &tauri::AppHandle<R> {
        &self.app
    }

    pub fn manager(&self) -> &Arc<crate::browser::BrowserManager> {
        &self.manager
    }
}

#[cfg(feature = "desktop")]
impl<R: tauri::Runtime> BrowserAgentHost for DesktopBrowserAgentHost<R> {
    fn emit_event(&self, event: &str, payload: serde_json::Value) {
        let _ = tauri::Emitter::emit(&self.app, event, payload);
    }

    fn on_approvals_changed(&self, pending: &[PendingApproval]) {
        super::service::notify_desktop_approvals(&self.app, pending);
    }

    fn resolve_tab(&self, browser_id: &str) -> Option<ResolvedTab> {
        let state = self.manager.get_state(browser_id).ok()?;
        Some(ResolvedTab {
            browser_id: state.browser_id,
            url: state.url,
            webview_label: state.webview_label,
            generation: state.generation,
            is_private: state.profile_id.is_private(),
        })
    }

    fn list_tabs(&self) -> Vec<BrowserSessionSummary> {
        self.manager.list_sessions()
    }

    fn tab_url(&self, browser_id: &str) -> Option<String> {
        self.manager.tab_url(browser_id)
    }

    fn data_dir(&self) -> Option<PathBuf> {
        self.data_dir.clone()
    }

    fn run_tool<'a>(&'a self, request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse> {
        Box::pin(async move {
            crate::ipc::browser_cli::execute_desktop_request(&self.app, &self.manager, request)
                .await
        })
    }

    fn run_framed_ipc<'a>(
        &'a self,
        reader: &'a mut (dyn tokio::io::AsyncRead + Unpin + Send),
        writer: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    ) -> HostFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            crate::ipc::browser_cli::run_framed_ipc_loop(reader, writer, &self.app, &self.manager)
                .await
        })
    }
}

/// Headless daemon implementation used when the binary was built without `desktop` (no Chromium
/// engine compiled in) or when no headless browser backend is configured.
///
/// Listing ops answer cleanly with an empty session list, window-only ops answer typed
/// `UNSUPPORTED` (`reason: "headless"`), and all engine/page ops answer typed
/// [`BROWSER_ENGINE_NOT_IN_BUILD`].
pub struct NoEngineBrowserAgentHost {
    events: Option<EventSink>,
    data_dir: Option<PathBuf>,
}

impl NoEngineBrowserAgentHost {
    pub fn new(events: Option<EventSink>, data_dir: Option<PathBuf>) -> Self {
        Self { events, data_dir }
    }
}

impl BrowserAgentHost for NoEngineBrowserAgentHost {
    fn emit_event(&self, event: &str, payload: serde_json::Value) {
        if let Some(sink) = &self.events {
            sink(event, payload);
        }
    }

    fn resolve_tab(&self, _browser_id: &str) -> Option<ResolvedTab> {
        None
    }

    fn list_tabs(&self) -> Vec<BrowserSessionSummary> {
        Vec::new()
    }

    fn data_dir(&self) -> Option<PathBuf> {
        self.data_dir.clone()
    }

    fn is_headless(&self) -> bool {
        true
    }

    fn run_tool<'a>(&'a self, request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse> {
        Box::pin(async move {
            match request {
                BrowserCliRequest::List | BrowserCliRequest::TabList => BrowserCliResponse::List {
                    sessions: Vec::new(),
                },
                BrowserCliRequest::Identify => BrowserCliResponse::Identified { browser: None },
                BrowserCliRequest::Download { action, id, .. } if action == "list" => {
                    let _ = id;
                    BrowserCliResponse::Downloads {
                        downloads: crate::browser::download::list_downloads(),
                    }
                }
                BrowserCliRequest::Download { action, id, .. } if action == "cancel" => match id {
                    Some(id) => {
                        let cancelled = crate::browser::download::cancel_download(&id);
                        BrowserCliResponse::DownloadCancelled { id, cancelled }
                    }
                    None => BrowserCliResponse::Error {
                        code: super::protocol::BROWSER_CLI_REQUEST_INVALID.into(),
                        details: None,
                        message: "download cancel requires an id".into(),
                    },
                },
                BrowserCliRequest::Focus { .. }
                | BrowserCliRequest::NativeInput { .. }
                | BrowserCliRequest::TabSwitch { .. }
                | BrowserCliRequest::OpenFile { .. }
                | BrowserCliRequest::OpenInboundUrl { .. }
                | BrowserCliRequest::RemoteAttach { .. }
                | BrowserCliRequest::Extensions { .. } => headless_unsupported_response(),
                _ => engine_not_in_build_response(),
            }
        })
    }
}
