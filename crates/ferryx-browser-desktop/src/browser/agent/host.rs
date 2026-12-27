//! Desktop Tauri implementation of [`BrowserAgentHost`].

use std::path::PathBuf;
use std::sync::Arc;

use ferryx_browser::browser::{BrowserError, BrowserSessionSummary};
use ferryx_browser_host::browser::agent::authority::PendingApproval;
use ferryx_browser_host::browser::agent::host::{BrowserAgentHost, HostFuture, ResolvedTab};
use ferryx_browser_host::browser_cli::{BrowserCliRequest, BrowserCliResponse};

/// Desktop implementation backed by `tauri::AppHandle` and `BrowserManager`.
pub struct DesktopBrowserAgentHost<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    manager: Arc<ferryx_browser::browser::BrowserManager>,
    data_dir: Option<PathBuf>,
}

impl<R: tauri::Runtime> DesktopBrowserAgentHost<R> {
    pub fn new(
        app: tauri::AppHandle<R>,
        manager: Arc<ferryx_browser::browser::BrowserManager>,
    ) -> Self {
        Self {
            app,
            manager,
            data_dir: super::service::production_data_dir(),
        }
    }

    pub fn with_data_dir(
        app: tauri::AppHandle<R>,
        manager: Arc<ferryx_browser::browser::BrowserManager>,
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

    pub fn manager(&self) -> &Arc<ferryx_browser::browser::BrowserManager> {
        &self.manager
    }
}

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
            crate::ipc_browser_cli::execute_desktop_request(&self.app, &self.manager, request).await
        })
    }

    fn run_framed_ipc<'a>(
        &'a self,
        reader: &'a mut (dyn tokio::io::AsyncRead + Unpin + Send),
        writer: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    ) -> HostFuture<'a, Result<(), BrowserError>> {
        Box::pin(async move {
            crate::ipc_browser_cli::run_framed_ipc_loop(reader, writer, &self.app, &self.manager)
                .await
        })
    }
}
