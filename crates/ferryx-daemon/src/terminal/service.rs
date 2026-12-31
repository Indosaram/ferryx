//! Thin `src-tauri` wrapper around [`ferryx_terminal_runtime::service::TerminalService`] that
//! wires the daemon's keeper bridge, legacy predecessor routes, Windows pane adopter, and QA
//! liveness hooks while preserving every existing `crate::terminal::TerminalService` method and
//! signature.

use crate::terminal::{PtyError, PtyManager, SessionAttachment, TerminalOutputHub, TerminalSignal};
use std::ops::Deref;
use std::sync::Arc;

#[cfg(windows)]
pub use ferryx_terminal_runtime::service::PaneAdoptFn;
pub use ferryx_terminal_runtime::service::{
    auto_resume_suspension, local_live_info, remote_live_info, LegacyRouteCleaner, PaneHistory,
    PasteCancelOutcome, PasteChunkError,
};
#[cfg(unix)]
pub use ferryx_terminal_runtime::service::{
    keeper_start_time_ms, KeeperBridge, KeeperChunk, KeeperLiveStatus,
};

#[derive(Clone)]
pub struct TerminalService {
    inner: ferryx_terminal_runtime::service::TerminalService,
    #[cfg(unix)]
    keeper: Arc<parking_lot::RwLock<Option<Arc<crate::daemon::keeper_session::KeeperRuntime>>>>,
    legacy_routes: crate::daemon::proxy::LegacyRoutes,
}

impl Deref for TerminalService {
    type Target = ferryx_terminal_runtime::service::TerminalService;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl ferryx_remote_gateway::AsTerminalRuntimeArc for TerminalService {
    fn as_terminal_runtime_arc(
        self: Arc<Self>,
    ) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        self.inner_arc()
    }
}

impl Default for TerminalService {
    fn default() -> Self {
        Self::new(
            Arc::new(PtyManager::new()),
            Arc::new(TerminalOutputHub::default()),
        )
    }
}

impl TerminalService {
    #[cfg(all(unix, feature = "test-support"))]
    pub fn with_remote_connector_for_test(connector: Arc<dyn super::remote::Connector>) -> Self {
        let inner =
            ferryx_terminal_runtime::service::TerminalService::with_remote_connector_for_test(
                connector,
            );
        let legacy_routes: crate::daemon::proxy::LegacyRoutes = Arc::default();
        inner.set_legacy_route_cleaner(Arc::new(super::daemon_bridge::DaemonLegacyRouteCleaner(
            Arc::clone(&legacy_routes),
        )));
        Self {
            inner,
            keeper: Arc::new(parking_lot::RwLock::new(None)),
            legacy_routes,
        }
    }

    pub fn new(pty_manager: Arc<PtyManager>, output_hub: Arc<TerminalOutputHub>) -> Self {
        // The PTY core reaches the daemon's pane jobs and QA recorder only through these.
        #[cfg(windows)]
        super::daemon_bridge::install_windows_pane_adopter();
        #[cfg(feature = "local-split-qa")]
        super::qa_liveness::install_pty_hooks();
        let inner = ferryx_terminal_runtime::service::TerminalService::new(pty_manager, output_hub);
        let legacy_routes: crate::daemon::proxy::LegacyRoutes = Arc::default();
        inner.set_legacy_route_cleaner(Arc::new(super::daemon_bridge::DaemonLegacyRouteCleaner(
            Arc::clone(&legacy_routes),
        )));
        let service = Self {
            inner,
            #[cfg(unix)]
            keeper: Arc::new(parking_lot::RwLock::new(None)),
            legacy_routes,
        };
        // The daemon owns the PTYs and their output hub, so the private QA
        // channel is installed here as well; without the runner env this is a
        // no-op and the daemon keeps no QA surface.
        #[cfg(feature = "local-split-qa")]
        super::qa_liveness::start(service.clone());
        #[cfg(feature = "local-split-qa")]
        super::qa_liveness::ensure_local_owner_control();
        service
    }

    /// Shared handle to the inner headless terminal runtime service.
    pub fn inner_arc(&self) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        Arc::new(self.inner.clone())
    }

    /// The predecessor routes; every `SessionRouter` built over this service shares this list.
    pub(crate) fn legacy_routes(&self) -> &crate::daemon::proxy::LegacyRoutes {
        &self.legacy_routes
    }

    /// Installs the keeper path, so every session the keeper still holds has its I/O dispatched to
    /// it. New sessions are unaffected: every spawn opens its master in this process.
    #[cfg(unix)]
    pub fn install_keeper(&self, keeper: Arc<crate::daemon::keeper_session::KeeperRuntime>) {
        let bridge: Arc<dyn KeeperBridge> = keeper.clone();
        self.inner.install_keeper_bridge(bridge);
        *self.keeper.write() = Some(keeper);
    }

    pub fn list_sessions(&self) -> Vec<String> {
        self.inner.list_sessions()
    }

    pub fn attach_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<SessionAttachment, PtyError> {
        self.inner.attach_with_sequence(session_id, after_sequence)
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), PtyError> {
        self.inner.write_input(session_id, data)
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.inner.resize(session_id, cols, rows)
    }

    pub fn signal(&self, session_id: &str, signal: TerminalSignal) -> Result<(), PtyError> {
        self.inner.signal(session_id, signal)
    }

    #[cfg(unix)]
    pub fn keeper(&self) -> Option<Arc<crate::daemon::keeper_session::KeeperRuntime>> {
        self.keeper.read().clone()
    }

    /// Drains a reattached keeper session's bytes into the hub.
    #[cfg(unix)]
    pub fn pump_keeper_output(
        &self,
        session_id: &str,
        mut rx: tokio::sync::mpsc::Receiver<crate::daemon::keeper_session::KeeperOutput>,
        history_starts_midstream: bool,
    ) {
        let (tx, chunk_rx) = tokio::sync::mpsc::channel(64);
        self.inner
            .pump_keeper_output(session_id, chunk_rx, history_starts_midstream);
        ferryx_foundation::task::spawn(async move {
            while let Some(item) = rx.recv().await {
                if tx
                    .send(super::daemon_bridge::keeper_chunk_from_output(item))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
}
