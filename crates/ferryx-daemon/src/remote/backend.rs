use crate::terminal::{AttachmentSnapshot, SessionAttachment, TerminalService, TerminalSignal};
use futures_util::future::BoxFuture;
use std::ops::Deref;
use std::path::PathBuf;

pub use ferryx_terminal_runtime::remote_backend::*;

/// The router retains Local/SSH/legacy transport and generation validation;
/// the shared service supplies authoritative metadata to HTTP and IPC alike.
impl RemoteSessionBackend for crate::daemon::session_service::DaemonSessionService {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), OutcomeAckError>> {
        self.router().acknowledge_agent_outcome(session_id)
    }
    fn recovery<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RecoveryStream>, String>> {
        self.router().recovery(id)
    }
    fn write_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        self.router().write_generation(id, generation, data)
    }
    fn resize_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.router().resize_generation(id, generation, cols, rows)
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            let mut sessions = RemoteSessionBackend::list_sessions(self.router()).await;
            self.hide_closing_sessions(&mut sessions).await;
            sessions
        })
    }
    fn grid_hub(
        &self,
        id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        self.router().grid_hub(id)
    }
    fn screen_hub(
        &self,
        id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        self.router().screen_hub(id)
    }
    fn describe_session<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        Box::pin(async move {
            let mut details = self.router().describe_session(id).await?;
            self.project_session_metadata(&mut details);
            Ok(details)
        })
    }
    fn live_cwd<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
        // On Windows (where PEB CurrentDirectory stays frozen at spawn for pwsh/WSL), prefer
        // shell-reported OSC 7 / OSC 9;9 PWD from the single daemon ScreenMirror; on Unix keep
        // kernel `process_cwd(pid)` authoritative so untrusted PTY output cannot spoof CWD.
        let osc_cwd = self
            .router()
            .screen_hub(id)
            .and_then(|hub| hub.session_pwd(id));
        let pid = self.machine_pty(id).and_then(|session| session.pid());
        Box::pin(async move {
            #[cfg(windows)]
            if let Some(cwd) = osc_cwd {
                return Some(crate::daemon::session_service::normalize_process_cwd(&cwd));
            }
            let os_cwd = if let Some(pid) = pid {
                ferryx_foundation::blocking::run_blocking(move || {
                    Ok(ferryx_foundation::util::process_cwd(pid))
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            #[cfg(not(windows))]
            let chosen = os_cwd.or(osc_cwd);
            #[cfg(windows)]
            let chosen = os_cwd;
            chosen.map(|cwd| crate::daemon::session_service::normalize_process_cwd(&cwd))
        })
    }
    fn pty_incarnation(&self, id: &str) -> Option<String> {
        self.machine_pty(id)?.incarnation().map(str::to_owned)
    }

    fn paired_recovery_outcome<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemotePairedRecoveryOutcome>, String>> {
        self.router().paired_recovery_outcome(id)
    }
    fn attach_with_sequence<'a>(
        &'a self,
        id: &'a str,
        after: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
        self.router().attach_with_sequence(id, after)
    }
    fn snapshot_with_sequence<'a>(
        &'a self,
        id: &'a str,
        after: Option<u64>,
    ) -> BoxFuture<'a, Result<AttachmentSnapshot, String>> {
        self.router().snapshot_with_sequence(id, after)
    }
    fn write_input<'a>(&'a self, id: &'a str, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        self.router().write_input(id, data)
    }
    fn resize<'a>(
        &'a self,
        id: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.router().resize(id, cols, rows)
    }
    fn signal<'a>(
        &'a self,
        id: &'a str,
        signal: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.router().signal(id, signal)
    }
    fn restore_desktop_geometry<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some((cols, rows)) = self.desktop_geometry(id) {
                self.resize_session(id, cols, rows).await
            } else {
                Ok(())
            }
        })
    }
}

impl RemoteSessionBackend for TerminalService {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), OutcomeAckError>> {
        RemoteSessionBackend::acknowledge_agent_outcome(self.deref(), session_id)
    }
    fn recovery<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RecoveryStream>, String>> {
        RemoteSessionBackend::recovery(self.deref(), id)
    }
    fn write_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::write_generation(self.deref(), id, generation, data)
    }
    fn resize_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::resize_generation(self.deref(), id, generation, cols, rows)
    }
    fn grid_hub(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        RemoteSessionBackend::grid_hub(self.deref(), session_id)
    }
    fn screen_hub(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        RemoteSessionBackend::screen_hub(self.deref(), session_id)
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        RemoteSessionBackend::list_sessions(self.deref())
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        RemoteSessionBackend::describe_session(self.deref(), session_id)
    }
    fn live_cwd<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
        RemoteSessionBackend::live_cwd(self.deref(), session_id)
    }
    fn pty_incarnation(&self, session_id: &str) -> Option<String> {
        RemoteSessionBackend::pty_incarnation(self.deref(), session_id)
    }
    fn paired_recovery_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemotePairedRecoveryOutcome>, String>> {
        RemoteSessionBackend::paired_recovery_outcome(self.deref(), session_id)
    }
    fn attach_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
        RemoteSessionBackend::attach_with_sequence(self.deref(), session_id, after_sequence)
    }
    fn snapshot_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<AttachmentSnapshot, String>> {
        RemoteSessionBackend::snapshot_with_sequence(self.deref(), session_id, after_sequence)
    }
    fn write_input<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::write_input(self.deref(), session_id, data)
    }
    fn resize<'a>(
        &'a self,
        session_id: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::resize(self.deref(), session_id, cols, rows)
    }
    fn signal<'a>(
        &'a self,
        session_id: &'a str,
        signal: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::signal(self.deref(), session_id, signal)
    }
    fn restore_desktop_geometry<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        RemoteSessionBackend::restore_desktop_geometry(self.deref(), session_id)
    }
}
