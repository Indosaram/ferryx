//! Thin adapter connecting `ferryx-terminal-runtime`'s daemon-free seam traits to
//! `src-tauri`'s `daemon::keeper_session`, `daemon::proxy`, and `daemon::supervisor_peer_win`.

#[cfg(unix)]
use crate::daemon::keeper_session::{KeeperOutput, KeeperRuntime};
use ferryx_terminal_runtime::service::LegacyRouteCleaner;
#[cfg(unix)]
use ferryx_terminal_runtime::service::{KeeperBridge, KeeperChunk, KeeperLiveStatus};

#[cfg(unix)]
pub(crate) fn keeper_chunk_from_output(output: KeeperOutput) -> KeeperChunk {
    match output {
        KeeperOutput::Gap => KeeperChunk::Gap,
        KeeperOutput::Bytes { offset, data } => KeeperChunk::Bytes {
            offset,
            data: bytes::Bytes::from(data),
        },
    }
}

#[cfg(unix)]
impl KeeperBridge for KeeperRuntime {
    fn owns(&self, session_id: &str) -> bool {
        KeeperRuntime::owns(self, session_id)
    }

    fn holds_ownership_of(&self, session_id: &str) -> bool {
        KeeperRuntime::holds_ownership_of(self, session_id)
    }

    fn revoke_vault_capability(&self, session_id: &str) {
        let _ = KeeperRuntime::revoke_vault_capability(self, session_id);
    }

    fn forget_ended_session(&self, session_id: &str) {
        let _ = KeeperRuntime::forget_ended_session(self, session_id);
    }

    fn geometry(&self, session_id: &str) -> Option<(u16, u16)> {
        KeeperRuntime::ownership(self)
            .store()
            .load()
            .ok()?
            .sessions
            .get(session_id)
            .map(|record| (record.cols, record.rows))
            .filter(|(cols, rows)| *cols > 0 && *rows > 0)
    }

    fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), String> {
        KeeperRuntime::write_input(self, session_id, data).map_err(|error| error.to_string())
    }

    fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        KeeperRuntime::resize(self, session_id, cols, rows).map_err(|error| error.to_string())
    }

    fn signal(
        &self,
        session_id: &str,
        signal: crate::terminal::TerminalSignal,
    ) -> Result<(), String> {
        KeeperRuntime::signal(self, session_id, signal).map_err(|error| error.to_string())
    }

    fn close_authorized(
        &self,
        session_id: &str,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        KeeperRuntime::close_authorized(self, session_id, authorize)
            .map_err(|error| error.to_string())
    }

    fn owned_sessions(&self) -> Vec<String> {
        KeeperRuntime::owned_sessions(self)
    }

    fn statuses(&self) -> Vec<KeeperLiveStatus> {
        KeeperRuntime::statuses(self)
            .into_iter()
            .map(|status| KeeperLiveStatus {
                session_id: status.session_id,
                pid: status.pid,
                process_start_time: status.process_start_time,
            })
            .collect()
    }
}

pub(crate) struct DaemonLegacyRouteCleaner(pub(crate) crate::daemon::proxy::LegacyRoutes);

impl LegacyRouteCleaner for DaemonLegacyRouteCleaner {
    fn forget_ended_session_route<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, ()> {
        #[cfg(unix)]
        {
            Box::pin(crate::daemon::proxy::forget_ended_session_route(
                &self.0, session_id,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = session_id;
            Box::pin(std::future::ready(()))
        }
    }
}

#[cfg(windows)]
pub(crate) fn install_windows_pane_adopter() {
    ferryx_terminal_runtime::service::TerminalService::install_pane_adopter(
        crate::daemon::supervisor_peer_win::sys::adopt_pane,
    );
}
