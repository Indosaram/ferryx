use crate::terminal::remote::RemoteConnectionState;
use crate::terminal::{
    AttachmentSnapshot, PtySessionState, SessionAttachment, TerminalService, TerminalSignal,
};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRecoveryStatus {
    pub state: RemoteConnectionState,
    pub generation: u64,
}

pub type RecoveryStream = BoxStream<'static, RemoteRecoveryStatus>;

/// Why an outcome acknowledgement failed, classified where the failure is known
/// so callers never interpret backend messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutcomeAckError {
    /// No backend knows the session, including one that vanished mid-request.
    #[error("Session not found")]
    UnknownSession,
    /// The session exists but never opted in to program status.
    #[error("Session has no program status mirror")]
    NoMirror,
    #[error("Outcome acknowledgement unsupported")]
    Unsupported,
    /// The acknowledgement was never handed to the owning host.
    #[error("Outcome acknowledgement did not reach the owner: {0}")]
    Unreachable(String),
    /// The acknowledgement may or may not have reached the owning host.
    #[error("Outcome acknowledgement may not have reached the owner: {0}")]
    Uncertain(String),
    /// The owning backend answered and refused it.
    #[error("Outcome acknowledgement rejected: {0}")]
    Rejected(String),
}

impl OutcomeAckError {
    /// The structured code a daemon answers this failure with.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::UnknownSession => "SESSION_NOT_FOUND",
            Self::NoMirror => "OUTCOME_ACK_NO_MIRROR",
            Self::Unsupported => "OUTCOME_ACK_UNSUPPORTED",
            Self::Unreachable(_) => "OUTCOME_ACK_UNREACHABLE",
            Self::Uncertain(_) => "OUTCOME_ACK_UNCERTAIN",
            Self::Rejected(_) => "OUTCOME_ACK_REJECTED",
        }
    }
    /// Rebuilds a failure from a daemon's structured error code. A daemon that
    /// answers without a known code refused the acknowledgement.
    pub(crate) fn from_daemon_code(code: Option<&str>, message: String) -> Self {
        match code {
            Some("SESSION_NOT_FOUND") => Self::UnknownSession,
            Some("OUTCOME_ACK_NO_MIRROR") => Self::NoMirror,
            Some("OUTCOME_ACK_UNSUPPORTED") => Self::Unsupported,
            Some("OUTCOME_ACK_UNREACHABLE") => Self::Unreachable(message),
            Some("OUTCOME_ACK_UNCERTAIN") => Self::Uncertain(message),
            _ => Self::Rejected(message),
        }
    }
    /// Classifies the failure code of a paired actor operation.
    pub(crate) fn paired(code: String) -> Self {
        match code.as_str() {
            "TIMEOUT" | "PAIRED_UNCERTAIN_SEND" => Self::Uncertain(code),
            _ => Self::Unreachable(code),
        }
    }
}

pub(crate) fn recovery_stream(
    rx: tokio::sync::watch::Receiver<crate::terminal::remote::RemoteSessionDetails>,
) -> RecoveryStream {
    // `rx` wakes on every output read (cursor advances); only a new (state, generation) pair is
    // yielded, and the first one always is.
    Box::pin(futures_util::stream::unfold(
        (rx, None::<RemoteRecoveryStatus>),
        |(mut rx, last)| async move {
            loop {
                if last.is_some() && rx.changed().await.is_err() {
                    return None;
                }
                let status = {
                    let details = rx.borrow_and_update();
                    RemoteRecoveryStatus {
                        state: details.state,
                        generation: details.generation,
                    }
                };
                if last.as_ref() != Some(&status) {
                    return Some((status.clone(), (rx, Some(status))));
                }
            }
        },
    ))
}
use std::path::PathBuf;

/// Minimal details of a terminal session required by Remote Gateway routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSessionDetails {
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub worktree_label: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub running: bool,
    pub cols: u16,
    pub rows: u16,
    /// True when the backend holds this session's output hub itself (a local PTY, a keeper
    /// pane or an SSH controller's hub) rather than answering attaches from a predecessor
    /// daemon. A reader of such a session is served from the hub's own screen mirror instead
    /// of replaying retained history into a private parser. Defaults to `false`; the
    /// hub-owning router sets it.
    #[doc(hidden)]
    pub hub_owned: bool,
}

impl Default for RemoteSessionDetails {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            workspace_id: None,
            worktree_label: None,
            worktree_path: None,
            running: false,
            cols: 80,
            rows: 24,
            hub_owned: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePairedRecoveryOutcome {
    pub backend_session_id: String,
    pub daemon_epoch: String,
    pub incarnation: String,
    pub generation: Option<u64>,
    pub state: String,
    pub blocked_reason: Option<String>,
    pub exit_code: Option<i32>,
}

/// Object-safe abstraction for session routing across local and legacy daemon backends.
pub trait RemoteSessionBackend: Send + Sync {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), OutcomeAckError>> {
        Box::pin(async { Err(OutcomeAckError::Unsupported) })
    }
    /// None identifies a local PTY. Errors must never downgrade SSH to local input.
    fn recovery<'a>(
        &'a self,
        _id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RecoveryStream>, String>> {
        Box::pin(async { Ok(None) })
    }
    fn write_generation<'a>(
        &'a self,
        _id: &'a str,
        _generation: u64,
        _data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("Generation input unsupported".into()) })
    }
    fn resize_generation<'a>(
        &'a self,
        _id: &'a str,
        _generation: u64,
        _cols: u16,
        _rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("Generation resize unsupported".into()) })
    }
    /// The output hub whose screen mirror holds this session, when this process owns its PTY.
    /// Grid viewers of such a session read frames from that shared mirror instead of parsing
    /// the stream themselves.
    fn grid_hub(
        &self,
        _session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        None
    }
    /// The output hub whose shared screen mirror holds this session for read-only screen
    /// snapshots (local PTYs, keeper panes and SSH controller sessions this daemon owns).
    /// Defaults to [`Self::grid_hub`] so backends that only expose a grid hub keep working.
    fn screen_hub(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        self.grid_hub(session_id)
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>>;
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>>;
    /// The session shell's live working directory, when the backend owns a local PTY
    /// process it can inspect. `None` means unknown; callers fall back to `worktree_path`.
    fn live_cwd<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
        Box::pin(async { None })
    }
    /// The incarnation of the local PTY behind `session_id` (`PtySession::incarnation`), which
    /// fences sequenced input (`inputAckV1`). `None` when no local PTY of this backend serves it.
    fn pty_incarnation(&self, _session_id: &str) -> Option<String> {
        None
    }

    fn paired_recovery_outcome<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemotePairedRecoveryOutcome>, String>> {
        Box::pin(async { Ok(None) })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>>;
    /// The history `attach_with_sequence` would return, for a one-shot read: no output stream
    /// outlives the call (a legacy-owned session answers on a connection that is closed after
    /// `AttachOk`).
    fn snapshot_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<AttachmentSnapshot, String>> {
        Box::pin(async move {
            self.attach_with_sequence(session_id, after_sequence)
                .await
                .map(|attachment| attachment.snapshot)
        })
    }
    fn write_input<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>>;
    fn resize<'a>(
        &'a self,
        session_id: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn signal<'a>(
        &'a self,
        session_id: &'a str,
        signal: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn restore_desktop_geometry<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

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
        RemoteSessionBackend::list_sessions(self.router())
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
        // Only a local PTY has a process this host can inspect; legacy peers and SSH
        // sessions fall back to their worktree path.
        let pid = self.machine_pty(id).and_then(|session| session.pid());
        Box::pin(async move {
            let pid = pid?;
            ferryx_foundation::blocking::run_blocking(move || {
                Ok(crate::ipc::terminal::process_cwd(pid))
            })
            .await
            .ok()
            .flatten()
            .map(|cwd| crate::daemon::session_service::normalize_process_cwd(&cwd))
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
    fn grid_hub(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        let hub = self.output_hub();
        (hub.has_session(session_id)
            && !self.remote().contains(session_id)
            && !crate::terminal::paired_runtime::Runtime::owns(session_id))
        .then(|| std::sync::Arc::clone(hub))
    }
    fn screen_hub(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        let hub = self.output_hub();
        (hub.has_session(session_id) && !crate::terminal::paired_runtime::Runtime::owns(session_id))
            .then(|| std::sync::Arc::clone(hub))
    }
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), OutcomeAckError>> {
        Box::pin(async move {
            if crate::terminal::paired_runtime::Runtime::owns(session_id) {
                // Paired: Ok means the acknowledgement was sent to the owner. The
                // owner wire has no correlation id, so its rejection is consumed
                // by the proxy and never reaches (or tears down) this caller.
                // The operation is refused only when no actor owns the session.
                let operation = self
                    .paired()
                    .acknowledge_agent_outcome(session_id)
                    .map_err(|_| OutcomeAckError::UnknownSession)?;
                return operation
                    .await
                    .map_err(|failure| OutcomeAckError::paired(failure.message));
            }
            let hub = self.output_hub();
            match hub.acknowledge_program_outcome(session_id) {
                Some(_) => Ok(()),
                // Checked after the attempt, so a session that vanished meanwhile is unknown.
                None if !hub.has_session(session_id) => Err(OutcomeAckError::UnknownSession),
                None => Err(OutcomeAckError::NoMirror),
            }
        })
    }
    fn recovery<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RecoveryStream>, String>> {
        Box::pin(async move {
            if !self.remote().contains(id) {
                return Ok(None);
            }
            self.remote()
                .subscribe(id)
                .map(recovery_stream)
                .map(Some)
                .map_err(|e| e.to_string())
        })
    }
    fn write_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.write_input_operation(id, generation, data.to_vec())
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())
        })
    }
    fn resize_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.resize_operation(id, generation, cols, rows)
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())
        })
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        let sessions = TerminalService::list_sessions(self);
        Box::pin(async move { sessions })
    }
    fn pty_incarnation(&self, session_id: &str) -> Option<String> {
        self.get_session(session_id)?
            .incarnation()
            .map(str::to_owned)
    }

    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let session = self.get_session(session_id);
        let id_owned = session_id.to_string();
        Box::pin(async move {
            match session {
                Some(session) => {
                    let (cols, rows) = session.get_size();
                    let running = matches!(
                        session.state(),
                        PtySessionState::Running | PtySessionState::Starting
                    );
                    let worktree_path = session.worktree_path();
                    Ok(RemoteSessionDetails {
                        session_id: session.id().to_string(),
                        workspace_id: None,
                        worktree_label: None,
                        worktree_path,
                        running,
                        cols,
                        rows,
                        hub_owned: false,
                    })
                }
                None => Err(format!("Session '{id_owned}' not found")),
            }
        })
    }

    fn attach_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'_, Result<SessionAttachment, String>> {
        let res = self
            .attach_with_sequence(session_id, after_sequence)
            .map_err(|e| e.to_string());
        Box::pin(async move { res })
    }

    fn snapshot_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'_, Result<AttachmentSnapshot, String>> {
        let res = self
            .attach_with_sequence(session_id, after_sequence)
            .map(|attachment| attachment.snapshot)
            .map_err(|e| e.to_string());
        Box::pin(async move { res })
    }

    fn write_input(&self, session_id: &str, data: &[u8]) -> BoxFuture<'_, Result<(), String>> {
        let res = self
            .write_input(session_id, data)
            .map_err(|e| e.to_string());
        Box::pin(async move { res })
    }

    fn resize(&self, session_id: &str, cols: u16, rows: u16) -> BoxFuture<'_, Result<(), String>> {
        let res = self
            .resize(session_id, cols, rows)
            .map_err(|e| e.to_string());
        Box::pin(async move { res })
    }

    fn signal(
        &self,
        session_id: &str,
        signal: TerminalSignal,
    ) -> BoxFuture<'_, Result<(), String>> {
        let res = self.signal(session_id, signal).map_err(|e| e.to_string());
        Box::pin(async move { res })
    }
}

#[cfg(test)]
mod recovery_stream_tests {
    use super::*;
    use futures_util::{FutureExt, StreamExt};

    fn details() -> crate::terminal::remote::RemoteSessionDetails {
        serde_json::from_value(serde_json::json!({
            "descriptor": {
                "backendSessionId": "ssh-1",
                "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target-1"},
                "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
                "clientRequestId": "ssh-1-request",
                "remoteCursor": "0",
                "cols": 80,
                "rows": 24
            },
            "state": "connected",
            "generation": 1,
            "attempts": 0,
            "failure": null,
            "replayGap": null,
            "pid": null
        }))
        .unwrap()
    }

    #[test]
    fn remote_status_key_recovery_stream_yields_only_state_or_generation_changes() {
        let (updates, rx) = tokio::sync::watch::channel(details());
        let mut stream = recovery_stream(rx);
        assert_eq!(
            stream.next().now_or_never(),
            Some(Some(RemoteRecoveryStatus {
                state: RemoteConnectionState::Connected,
                generation: 1
            })),
            "the first status is always yielded"
        );
        // What `notify_output` does to the `updates` watch on every output read.
        for cursor in 1..=100u64 {
            updates.send_modify(|details| {
                details.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(cursor);
            });
            assert!(
                stream.next().now_or_never().is_none(),
                "cursor-only wake {cursor} must not yield a status"
            );
        }
        updates.send_modify(|details| details.generation = 2);
        assert_eq!(
            stream.next().now_or_never(),
            Some(Some(RemoteRecoveryStatus {
                state: RemoteConnectionState::Connected,
                generation: 2
            })),
        );
        assert!(stream.next().now_or_never().is_none());
        drop(updates);
        assert_eq!(
            stream.next().now_or_never(),
            Some(None),
            "the stream ends with its session"
        );
    }
}
