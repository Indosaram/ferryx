use crate::daemon::session_lifecycle::{SessionLifecycleRegistry, SessionProcessState};
use crate::terminal::output_hub::{
    HistoryRange, OutputChunk, SessionAttachment, TerminalOutputHub,
};
use crate::terminal::{PtyError, PtyManager, PtySession, TerminalSignal};
use crate::worktree::manager::WorktreeManager;
use parking_lot::Mutex;
use portable_pty::CommandBuilder;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{broadcast, watch};

/// How long the output of a PTY that ended before its first attach is kept for that attach.
const UNATTACHED_EXIT_OUTPUT_RETENTION: std::time::Duration = std::time::Duration::from_secs(30);

fn ssh_command_with_pane_env(
    command: &str,
    env: &[(String, String)],
    windows: bool,
    executor: crate::ssh::runtime::RemoteExecutor,
) -> String {
    let mut prefix = String::new();
    for key in super::spawn_env::STALE_PANE_ENV {
        if windows {
            prefix.push_str(&format!("$env:{key}=$null; "));
        } else {
            prefix.push_str(&format!("unset {key}; "));
        }
    }
    let hooks = env
        .iter()
        .find(|(key, _)| key == "GIT_CONFIG_VALUE_0")
        .map(|(_, value)| value);
    if let Some(hooks) = hooks {
        if windows {
            let hooks = crate::ssh::runtime::powershell_data(hooks);
            prefix.push_str(&format!(
                "$fxBase=0; $fxCount=$env:GIT_CONFIG_COUNT; \
                 $fxValid=($null -eq $fxCount) -or ([int]::TryParse($fxCount,[ref]$fxBase) -and $fxBase -ge 0 -and $fxBase -le 2147483645); \
                 $fxEntries=@(Get-ChildItem Env: | Where-Object {{ $_.Name -like 'GIT_CONFIG_KEY_*' }}).Count; \
                 $fxValid=$fxValid -and $fxBase -le $fxEntries; \
                 if ($fxValid) {{ for ($fxI=0;$fxI -lt $fxBase;$fxI++) {{ \
                 if (-not (Test-Path \"Env:GIT_CONFIG_KEY_$fxI\") -or -not (Test-Path \"Env:GIT_CONFIG_VALUE_$fxI\")) {{ $fxValid=$false; break }} }} }}; \
                 $fxNext=$fxBase+1; \
                 if ($fxValid -and -not (Test-Path \"Env:GIT_CONFIG_KEY_$fxBase\") -and -not (Test-Path \"Env:GIT_CONFIG_VALUE_$fxBase\") \
                 -and -not (Test-Path \"Env:GIT_CONFIG_KEY_$fxNext\") -and -not (Test-Path \"Env:GIT_CONFIG_VALUE_$fxNext\")) {{ \
                 Set-Item \"Env:GIT_CONFIG_KEY_$fxBase\" 'core.hooksPath'; Set-Item \"Env:GIT_CONFIG_VALUE_$fxBase\" {hooks}; \
                 Set-Item \"Env:GIT_CONFIG_KEY_$fxNext\" 'notes.rewriteRef'; Set-Item \"Env:GIT_CONFIG_VALUE_$fxNext\" 'refs/notes/ferryx'; \
                 $env:FERRYX_GIT_CONFIG_START=[string]$fxBase; $env:FERRYX_GIT_CONFIG_LEN='2'; $env:GIT_CONFIG_COUNT=[string]($fxBase+2) }}; "
            ));
        } else {
            let hooks = crate::ssh::direct::quote_posix(hooks);
            prefix.push_str(&format!(
                "fx_base=${{GIT_CONFIG_COUNT-0}}; fx_valid=1; \
                 case \"$fx_base\" in ''|*[!0-9]*) fx_valid=0;; esac; \
                 [ \"${{#fx_base}}\" -le 9 ] || fx_valid=0; \
                 if [ \"$fx_valid\" = 1 ]; then \
                 fx_base=$(printf '%s' \"$fx_base\" | command awk '{{printf \"%.0f\", $0+0}}'); \
                 fx_entries=$(env | command awk '/^GIT_CONFIG_KEY_[0-9]+=/ {{n++}} END {{print n+0}}'); \
                 [ \"$fx_base\" -le \"$fx_entries\" ] || fx_valid=0; \
                 fx_i=0; while [ \"$fx_valid\" = 1 ] && [ \"$fx_i\" -lt \"$fx_base\" ]; do \
                 printenv \"GIT_CONFIG_KEY_$fx_i\" >/dev/null && printenv \"GIT_CONFIG_VALUE_$fx_i\" >/dev/null || fx_valid=0; fx_i=$((fx_i+1)); done; \
                 fx_next=$((fx_base+1)); \
                 for fx_i in \"$fx_base\" \"$fx_next\"; do \
                 if printenv \"GIT_CONFIG_KEY_$fx_i\" >/dev/null || printenv \"GIT_CONFIG_VALUE_$fx_i\" >/dev/null; then fx_valid=0; fi; done; \
                 if [ \"$fx_valid\" = 1 ]; then \
                 export \"GIT_CONFIG_KEY_$fx_base=core.hooksPath\" \"GIT_CONFIG_VALUE_$fx_base=\"{hooks} \
                 \"GIT_CONFIG_KEY_$fx_next=notes.rewriteRef\" \"GIT_CONFIG_VALUE_$fx_next=refs/notes/ferryx\" \
                 FERRYX_GIT_CONFIG_START=\"$fx_base\" FERRYX_GIT_CONFIG_LEN=2 GIT_CONFIG_COUNT=$((fx_base+2)); fi; fi; \
                 unset fx_base fx_valid fx_entries fx_i fx_next; "
            ));
        }
    }
    for (key, value) in env {
        if key.starts_with("GIT_CONFIG_")
            || matches!(
                key.as_str(),
                "FERRYX_GIT_CONFIG_START" | "FERRYX_GIT_CONFIG_LEN"
            )
        {
            continue;
        }
        if windows {
            let value = crate::ssh::runtime::powershell_data(value);
            if key == "PATH" {
                prefix.push_str(&format!("$env:PATH={value}+';'+$env:PATH; "));
            } else {
                prefix.push_str(&format!("$env:{key}={value}; "));
            }
        } else {
            let value = crate::ssh::direct::quote_posix(value);
            if key == "PATH" {
                prefix.push_str(&format!("export PATH={value}${{PATH:+:\"$PATH\"}}; "));
            } else {
                prefix.push_str(&format!("export {key}={value}; "));
            }
        }
    }
    if windows {
        return executor.command_mode(&format!("{prefix}& {command}"), true);
    }
    // `shell_plan` hands ssh a command already wrapped as `sh -c '<script>'`. The pane setup
    // above is POSIX syntax, so it belongs *inside* a wrapper: ssh passes the whole string to
    // the remote user's login shell, and a fish, csh or tcsh login shell cannot parse
    // `unset`/`export` outside the quotes. `executor.command` applies `quote_posix` to the
    // combined text, which round-trips the existing wrapper exactly.
    executor.command(&format!("{prefix}{command}"))
}

#[cfg(all(test, unix))]
mod pane_shell_env_tests {
    use super::*;

    #[test]
    fn ssh_shell_appends_to_remote_git_config_and_preserves_path() {
        let inputs = super::super::spawn_env::PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some("/remote/shim".into()),
            real_git_path: Some("/usr/bin/git".into()),
            git_hooks_dir: Some("/remote/hooks with space".into()),
            attribution_bin: Some("/remote/helper".into()),
            ..Default::default()
        };
        let env = super::super::spawn_env::compose_pane_env(&[], &inputs, false).env;
        let script = "printf '%s\\n' \"$GIT_CONFIG_COUNT\" \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_1\" \"$GIT_CONFIG_KEY_2\" \"$GIT_CONFIG_VALUE_2\" \"$FERRYX_GIT_CONFIG_START\" \"$PATH\" \"${FERRYX_GIT_SHIM_DEPTH-unset}\"";
        let wrapped = crate::ssh::runtime::RemoteExecutor::Sh.command(script);
        let command = ssh_command_with_pane_env(
            &wrapped,
            &env,
            false,
            crate::ssh::runtime::RemoteExecutor::Sh,
        );
        // The POSIX setup runs inside `sh -c '<script>'`; the login shell only parses the wrapper.
        assert!(command.starts_with("sh -c '"), "{command}");
        assert!(command.ends_with('\''), "{command}");
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "user.key")
            .env("GIT_CONFIG_VALUE_0", "first")
            .env("GIT_CONFIG_KEY_1", "other.key")
            .env("GIT_CONFIG_VALUE_1", "second")
            .env("FERRYX_GIT_SHIM_DEPTH", "7")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "4\nuser.key\nsecond\ncore.hooksPath\n/remote/hooks with space\n2\n/remote/shim:/usr/bin:/bin\nunset\n");
    }

    #[test]
    fn ssh_shell_leaves_malformed_remote_git_config_untouched() {
        let inputs = super::super::spawn_env::PaneEnvInputs {
            git_hooks_dir: Some("/remote/hooks".into()),
            ..Default::default()
        };
        let env = super::super::spawn_env::compose_pane_env(&[], &inputs, false).env;
        let script = "printf '%s\\n' \"$GIT_CONFIG_COUNT\" \"$GIT_CONFIG_KEY_0\" \"${FERRYX_GIT_CONFIG_START-unset}\"";
        let wrapped = crate::ssh::runtime::RemoteExecutor::Sh.command(script);
        let command = ssh_command_with_pane_env(
            &wrapped,
            &env,
            false,
            crate::ssh::runtime::RemoteExecutor::Sh,
        );
        assert!(command.starts_with("sh -c '"), "{command}");
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_COUNT", "abc")
            .env("GIT_CONFIG_KEY_0", "user.key")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "abc\nuser.key\nunset\n"
        );
    }
}

/// Ends a local session's output stream at PTY EOF. A command that exited before anyone
/// attached keeps its output for the first attach (which a spawn's caller issues right after
/// the spawn returns), bounded by `UNATTACHED_EXIT_OUTPUT_RETENTION`.
fn end_output(output_hub: &Arc<TerminalOutputHub>, session_id: &str) {
    if output_hub.end_session(session_id) {
        return;
    }
    let output_hub = Arc::clone(output_hub);
    let session_id = session_id.to_string();
    ferryx_foundation::task::spawn(async move {
        tokio::time::sleep(UNATTACHED_EXIT_OUTPUT_RETENTION).await;
        output_hub.remove_ended_session(&session_id);
    });
}

/// Most bytes one publish carries. Two full PTY reads, half of the relay's 64 KiB stream chunk.
const PUBLISH_BATCH_BYTES: usize = 32 * 1024;

/// Publishes a session's PTY output until its reader ends. Reads already waiting in the channel are
/// joined into one publish; it never waits for more, so output is not delayed.
async fn pump_output(
    service: &TerminalService,
    session_id: &str,
    pty_rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    publish_ack: Option<&super::session::OutputPublishAck>,
) {
    use crate::terminal::metrics::take_pty_read_timestamp;

    let mut held: Option<Vec<u8>> = None;
    loop {
        let mut batch = match held.take() {
            Some(chunk) => chunk,
            None => match pty_rx.recv().await {
                Some(chunk) => chunk,
                None => break,
            },
        };
        // The batch is as old as its first read.
        let read_unix_micros = take_pty_read_timestamp(session_id, batch.len());
        let mut reads = 1;
        while let Ok(chunk) = pty_rx.try_recv() {
            if batch.len() + chunk.len() > PUBLISH_BATCH_BYTES {
                held = Some(chunk);
                break;
            }
            take_pty_read_timestamp(session_id, chunk.len());
            batch.extend_from_slice(&chunk);
            reads += 1;
        }
        if let Some((_chunk, replies)) =
            service
                .output_hub
                .publish_with_replies(session_id, batch, read_unix_micros)
        {
            spawn_program_status_replies(service, session_id, replies);
        }
        // The reader counts reads, not publishes.
        if let Some(ack) = publish_ack {
            for _ in 0..reads {
                ack.published();
            }
        }
    }
}

/// Writes OSC 7501 support query replies the session's screen mirror produced to its PTY, on a
/// blocking worker so the output pump never waits for the PTY input queue.
///
/// The writer is the whole [`TerminalService`], not a `PtyManager`: `PtyManager::write_input`
/// resolves a direct `PtySession` first and a keeper-owned session has none, so routing replies
/// through it dropped every answer a keeper-hosted program asked for. `TerminalService::write_input`
/// has the keeper arm, and this runs on a blocking worker, so it calls the off-reactor form that
/// does not ask for a second hand-off.
fn spawn_program_status_replies(
    service: &TerminalService,
    session_id: &str,
    replies: Vec<Vec<u8>>,
) {
    if replies.is_empty() {
        return;
    }
    let service = service.clone();
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        for reply in replies {
            if let Err(error) = service.write_input_off_reactor(&session_id, &reply) {
                tracing::debug!(session_id, %error, "program status query reply not written");
                return;
            }
        }
    });
}

/// Publishes a keeper pane's output into its hub until the pump ends. Bytes are published with
/// their keeper log offset, which is the position a checkpoint of the hub state later names; a
/// seam arrives in band and is applied exactly between the bytes it separates, as a `ReplayGap` on
/// the hub's own sequence axis so a reader resyncs instead of assuming it missed nothing.
#[cfg(unix)]
async fn drain_keeper_output(
    output_hub: &Arc<TerminalOutputHub>,
    reply_service: &TerminalService,
    session_id: &str,
    rx: &mut tokio::sync::mpsc::Receiver<crate::daemon::keeper_session::KeeperOutput>,
) {
    while let Some(item) = rx.recv().await {
        match item {
            crate::daemon::keeper_session::KeeperOutput::Gap => {
                output_hub.publish_gap(session_id);
            }
            crate::daemon::keeper_session::KeeperOutput::Bytes { offset, data } => {
                let read_unix_micros =
                    crate::terminal::metrics::take_pty_read_timestamp(session_id, data.len());
                if let Some((_chunk, replies)) = output_hub.publish_logged_with_replies(
                    session_id,
                    offset,
                    data,
                    read_unix_micros,
                ) {
                    spawn_program_status_replies(reply_service, session_id, replies);
                }
            }
        }
    }
}

/// Runs one keeper verb without stalling the Tokio worker that called it.
///
/// Every keeper verb is a socket round trip behind a bounded pool: the pool waits on a condvar for
/// up to 30 s for a permit and the verb has its own 30 s deadline. Issued directly from an async
/// caller that pins a reactor worker for the length of the wait, and enough simultaneous keystrokes
/// stall output pumping and timers on the same runtime. On a multi-thread runtime the executor is
/// told to hand the worker off first; a current-thread runtime has no other worker to hand off to,
/// so the call runs inline rather than panicking.
#[cfg(unix)]
fn run_keeper_io<T>(operation: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        return tokio::task::block_in_place(operation);
    }
    operation()
}

#[derive(Clone)]
pub struct TerminalService {
    pty_manager: Arc<PtyManager>,
    output_hub: Arc<TerminalOutputHub>,
    remote: Arc<super::remote::RemoteRuntime>,
    paired: Arc<super::paired_runtime::Runtime>,
    lifecycle: Arc<Mutex<SessionLifecycleRegistry>>,
    pastes: Arc<PasteRegistry>,
    /// The keeper that still holds sessions an earlier build spawned on it, absent until the
    /// daemon's startup pass installs it. Every keeper branch below is a lookup on this; no new
    /// session is ever spawned on the keeper.
    #[cfg(unix)]
    keeper: Arc<parking_lot::RwLock<Option<Arc<crate::daemon::keeper_session::KeeperRuntime>>>>,
    /// The predecessors this daemon routes sessions to, shared with its `SessionRouter`.
    legacy_routes: crate::daemon::proxy::LegacyRoutes,
}

/// How long `cancel_paste` waits for the chunk in flight to stop at its next await point.
const PASTE_CANCEL_SETTLE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);
/// Idle paste records (completed, failed or cancelled) are kept this long so a late
/// `CancelPaste` still reports the exact count and a late chunk of a cancelled paste is refused.
const PASTE_RECORD_RETENTION: std::time::Duration = std::time::Duration::from_secs(600);
/// Upper bound on retained paste records across all sessions.
const MAX_PASTE_RECORDS: usize = 1024;

/// Outcome of `TerminalService::cancel_paste`. `bytes_written` is the exact count of the
/// paste's bytes the kernel accepted across all of its chunks when `settled`, else a lower bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteCancelOutcome {
    pub found: bool,
    pub bytes_written: u64,
    pub settled: bool,
}

/// Failure of one `PasteWrite` chunk.
#[derive(Debug)]
pub enum PasteChunkError {
    /// Refused (paste already cancelled) or stopped by `CancelPaste`; `bytes_written` is the
    /// exact count of this chunk's bytes the kernel accepted.
    Cancelled {
        bytes_written: usize,
    },
    /// The daemon holds no record of this paste; nothing was written.
    Unknown,
    Failed(PtyError),
}

impl From<PasteChunkError> for ferryx_foundation::ipc_error::IpcError {
    fn from(error: PasteChunkError) -> Self {
        match error {
            PasteChunkError::Cancelled { bytes_written } => Self::new(
                ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                    crate::daemon::protocol::PASTE_CANCELLED_CODE.into(),
                ),
                "Paste cancelled",
            )
            .with_details(serde_json::json!({
                "pasteCancelled": true,
                "inputWritten": bytes_written > 0,
                "bytesWritten": bytes_written,
                "bytesWrittenExact": true,
                "partial": bytes_written > 0,
            })),
            PasteChunkError::Unknown => Self::new(
                ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                    crate::daemon::protocol::PASTE_UNKNOWN_CODE.into(),
                ),
                "Paste unknown to this daemon",
            )
            .with_details(serde_json::json!({
                "pasteUnknown": true,
                "inputWritten": false,
                "bytesWritten": 0,
                "bytesWrittenExact": true,
                "partial": false,
            })),
            PasteChunkError::Failed(error) => Self::from(error),
        }
    }
}

struct PasteRecord {
    cancel: tokio_util::sync::CancellationToken,
    /// Bytes of this paste the kernel accepted, advanced by the writer as each syscall lands,
    /// so it is exact even when a chunk's future is dropped mid-write.
    accepted: Arc<std::sync::atomic::AtomicU64>,
    completed: bool,
    /// true while no chunk of this paste is in flight.
    idle: watch::Sender<bool>,
    touched: std::time::Instant,
}

impl PasteRecord {
    fn new() -> Self {
        Self {
            cancel: tokio_util::sync::CancellationToken::new(),
            accepted: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            completed: false,
            idle: watch::channel(true).0,
            touched: std::time::Instant::now(),
        }
    }
}

/// Identified pastes, keyed by (session id, paste id). Only `PasteWrite`/`CancelPaste` consult
/// it; ordinary input never does, so no ordinary byte can be refused or swallowed by it.
#[derive(Default)]
struct PasteRegistry {
    records: Mutex<std::collections::HashMap<(String, String), PasteRecord>>,
}

impl PasteRegistry {
    fn begin(&self, session_id: &str) -> Result<String, PtyError> {
        let mut records = self.records.lock();
        Self::prune(&mut records, MAX_PASTE_RECORDS - 1);
        if records.len() >= MAX_PASTE_RECORDS {
            return Err(PtyError::InputError {
                bytes_written: 0,
                message: "PASTE_REGISTRY_FULL".into(),
            });
        }
        let paste_id = uuid::Uuid::new_v4().to_string();
        records.insert(
            (session_id.to_string(), paste_id.clone()),
            PasteRecord::new(),
        );
        Ok(paste_id)
    }

    /// Drops expired idle records, then the oldest idle records beyond the requested limit.
    /// Only registration reserves an extra slot. In-flight records are never dropped.
    fn prune(records: &mut std::collections::HashMap<(String, String), PasteRecord>, limit: usize) {
        records.retain(|_, record| {
            !*record.idle.borrow() || record.touched.elapsed() < PASTE_RECORD_RETENTION
        });
        if records.len() <= limit {
            return;
        }
        let mut idle: Vec<_> = records
            .iter()
            .filter(|(_, record)| *record.idle.borrow())
            .map(|(key, record)| (record.touched, key.clone()))
            .collect();
        idle.sort_by_key(|(touched, _)| *touched);
        let excess = records.len() - limit;
        for (_, key) in idle.into_iter().take(excess) {
            records.remove(&key);
        }
    }

    /// Forgets every paste of a session that is going away; its in-flight chunk (if any) is
    /// cancelled so it stops at its next await point instead of holding the closing PTY.
    fn forget_session(&self, session_id: &str) {
        self.records.lock().retain(|(id, _), record| {
            if id == session_id {
                record.cancel.cancel();
                false
            } else {
                true
            }
        });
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
    #[cfg(all(test, unix))]
    pub(crate) fn with_remote_connector_for_test(
        connector: Arc<dyn super::remote::Connector>,
    ) -> Self {
        let mut service = Self::default();
        service.remote = Arc::new(super::remote::RemoteRuntime::with_connector(
            service.output_hub.clone(),
            connector,
        ));
        service
    }

    pub fn new(pty_manager: Arc<PtyManager>, output_hub: Arc<TerminalOutputHub>) -> Self {
        // The PTY core reaches the daemon's pane jobs and QA recorder only through these.
        #[cfg(windows)]
        ferryx_terminal::pty::install_pane_adopter(
            crate::daemon::supervisor_peer_win::sys::adopt_pane,
        );
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::install_pty_hooks();
        pty_manager.set_output_hub(output_hub.clone());
        let service = Self {
            remote: Arc::new(super::remote::RemoteRuntime::new(output_hub.clone())),
            paired: Arc::new(super::paired_runtime::Runtime::default()),
            pty_manager,
            output_hub,
            lifecycle: Arc::new(Mutex::new(SessionLifecycleRegistry::default())),
            pastes: Arc::new(PasteRegistry::default()),
            #[cfg(unix)]
            keeper: Arc::new(parking_lot::RwLock::new(None)),
            legacy_routes: Arc::default(),
        };
        // The daemon owns the PTYs and their output hub, so the private QA
        // channel is installed here as well; without the runner env this is a
        // no-op and the daemon keeps no QA surface.
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::start(service.clone());
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        service
    }

    pub fn paired(&self) -> &Arc<super::paired_runtime::Runtime> {
        &self.paired
    }

    /// The predecessor routes; every `SessionRouter` built over this service shares this list.
    pub(crate) fn legacy_routes(&self) -> &crate::daemon::proxy::LegacyRoutes {
        &self.legacy_routes
    }

    /// Installs the keeper path, so every session the keeper still holds has its I/O dispatched to
    /// it. New sessions are unaffected: every spawn opens its master in this process.
    #[cfg(unix)]
    pub fn install_keeper(&self, keeper: Arc<crate::daemon::keeper_session::KeeperRuntime>) {
        *self.keeper.write() = Some(keeper);
    }

    #[cfg(unix)]
    pub fn keeper(&self) -> Option<Arc<crate::daemon::keeper_session::KeeperRuntime>> {
        self.keeper.read().clone()
    }

    /// Serialized terminal state for `session_id`, the bytes a checkpoint commits.
    ///
    /// The keeper never parses these: a checkpoint is VT state only this process can derive, so the
    /// producer reads the hub and serializes. `None` for a session the hub has not seen yet, which
    /// makes the caller skip the checkpoint rather than commit an empty one.
    #[cfg(unix)]
    pub fn checkpoint_bytes(&self, session_id: &str) -> Option<Vec<u8>> {
        let snapshot = self.output_hub.export_session_state(session_id)?;
        match serde_json::to_vec(&snapshot) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                tracing::warn!(session_id, %error, "terminal state did not serialize for a checkpoint");
                None
            }
        }
    }

    /// [`Self::checkpoint_bytes`] paired with the absolute keeper log offset the state it returns
    /// covers: `(serialized state, log offset)`, both read under one hub lock.
    ///
    /// A keeper commits a checkpoint at this offset and stops serving the log below it. The pair
    /// must therefore be one observation: the hub applies chunks on another thread, so a state read
    /// and a separately read offset can disagree, and committing the larger number would drop log
    /// bytes the state never applied. `None` when the hub holds no state for the session or no log
    /// position describes it yet (nothing logged since registration, an import or a gap).
    #[cfg(unix)]
    pub fn checkpoint_snapshot(&self, session_id: &str) -> Option<(Vec<u8>, u64)> {
        let (snapshot, log_offset) = self
            .output_hub
            .export_session_state_with_log_offset(session_id)?;
        let log_offset = log_offset?;
        match serde_json::to_vec(&snapshot) {
            Ok(bytes) => Some((bytes, log_offset)),
            Err(error) => {
                tracing::warn!(session_id, %error, "terminal state did not serialize for a checkpoint");
                None
            }
        }
    }

    /// Applies a checkpoint's bytes to a recovered session, replacing whatever the hub held.
    ///
    /// Fallible because the caller's next step depends on it: a restore that only logs leaves the
    /// pump to queue the retained suffix onto parser state that never saw the checkpoint, and then
    /// commits that incomplete state back over the good one. The error refuses the attach instead,
    /// which keeps the durable record so the next startup pass retries with the checkpoint intact.
    #[cfg(unix)]
    pub fn restore_checkpoint(&self, session_id: &str, bytes: &[u8]) -> Result<(), String> {
        let snapshot = serde_json::from_slice(bytes).map_err(|error| {
            format!("a checkpoint for {session_id} did not deserialize: {error}")
        })?;
        self.output_hub
            .import_session_state(session_id, snapshot)
            .map_err(|error| format!("the hub refused a checkpoint for {session_id}: {error}"))
    }

    /// Drains a reattached keeper session's bytes into the hub.
    ///
    /// A recovered session already has hub state (from its checkpoint or the same daemon's earlier
    /// registration), so an existing hub must not be registered again: doing so would reset the
    /// sequence the keeper has been numbering against and misattribute every later byte.
    ///
    /// A session the keeper holds with **no** committed checkpoint is the other case, and it is the
    /// one that used to be lost: nothing in this process had ever seen it, so there was no hub entry
    /// at all -- `attach_with_sequence_ranges` then answered `SessionNotFound` for a session the
    /// keeper was serving, and every replayed byte was dropped by `publish_with_replies`, which
    /// returns `None` for a session with no hub. Registering here is safe precisely because there is
    /// no earlier sequence to preserve, and the geometry comes from the keeper's own record for the
    /// child so the mirror starts at the real size instead of a guess.
    ///
    /// `history_starts_midstream` is true when the recovered prefix was skipped **or** the keeper
    /// dropped bytes at a seam: either way this hub cannot serve a reader the session's first byte.
    /// The seam itself arrives as a [`crate::daemon::keeper_session::KeeperOutput::Gap`] item in the
    /// channel, so it is applied exactly where it belongs in the byte order.
    #[cfg(unix)]
    pub fn pump_keeper_output(
        &self,
        session_id: &str,
        mut rx: tokio::sync::mpsc::Receiver<crate::daemon::keeper_session::KeeperOutput>,
        history_starts_midstream: bool,
    ) {
        self.lifecycle.lock().mark_running(session_id.to_string());
        let mut registered = false;
        if !self.output_hub.has_session(session_id) {
            // The size the keeper recorded when it spawned the child, so a reattached session's
            // mirror starts at the geometry the program is actually drawing for; a record that is
            // absent or empty falls back to the 80x24 registration default.
            let (cols, rows) = self.keeper_geometry(session_id).unwrap_or((80, 24));
            drop(self.output_hub.register_session(session_id));
            self.output_hub.record_initial_size(session_id, cols, rows);
            registered = true;
        }
        if registered && history_starts_midstream {
            // Marked on the hub this call just registered and before any subscriber can take it. A
            // hub that already held bytes keeps its own floor: its history has a beginning, and
            // telling a reader otherwise would report a hole that is not there.
            self.output_hub.mark_history_gap(session_id);
        }
        // A recovered keeper session answers its program-status queries like a fresh one: this
        // daemon is the terminal that renders it. The opt-in is not inferable, so without this call
        // the mirror keeps `program_status: None` for the session's whole life and every report the
        // child sends is discarded.
        self.output_hub.enable_program_status(session_id);
        self.output_hub.enable_daemon_query_replies(session_id);
        let output_hub = Arc::clone(&self.output_hub);
        let lifecycle = Arc::clone(&self.lifecycle);
        let reply_service = self.clone();
        let session_id = session_id.to_string();
        ferryx_foundation::task::spawn(async move {
            drain_keeper_output(&output_hub, &reply_service, &session_id, &mut rx).await;
            reply_service.settle_ended_keeper_pane(&session_id).await;
            end_output(&output_hub, &session_id);
            let mut registry = lifecycle.lock();
            if registry.state(&session_id) != Some(SessionProcessState::Hibernated) {
                registry.remove(&session_id);
            }
        });
    }

    /// Whether `session_id` is served by the keeper rather than by a master this process holds.
    #[cfg(unix)]
    fn keeper_owns(&self, session_id: &str) -> bool {
        self.keeper
            .read()
            .as_ref()
            .is_some_and(|keeper| keeper.owns(session_id))
    }

    /// Whether a request for `session_id` belongs to this process because the keeper serves it.
    ///
    /// Distinct from [`Self::keeper_owns`], which is the I/O dispatch test, because the two answer
    /// different questions in a review: `keeper_owns` asks "where do these bytes go", this asks "is
    /// this session one of mine". The routing test cannot use `get_session`, which reads only the
    /// direct `PtySession` map: a session the keeper holds has no `PtySession` in this process, so
    /// the lookup is false for a session this daemon is serving.
    pub(crate) fn keeper_serves(&self, session_id: &str) -> bool {
        #[cfg(unix)]
        {
            self.keeper_owns(session_id)
        }
        #[cfg(not(unix))]
        {
            let _ = session_id;
            false
        }
    }

    /// Whether the durable table records `session_id` as a keeper pane, pump or no pump.
    ///
    /// Kept apart from [`Self::keeper_serves`], which answers the I/O routing question and is false
    /// until this generation has attached a pump. An id must not be reissued while a pane still
    /// holds it, and a pane recovered from the durable table on this boot holds its id before any
    /// pump exists -- so the ownership test needs this, not the routing test.
    pub(crate) fn keeper_holds(&self, session_id: &str) -> bool {
        #[cfg(unix)]
        {
            self.keeper()
                .is_some_and(|keeper| keeper.holds_ownership_of(session_id))
        }
        #[cfg(not(unix))]
        {
            let _ = session_id;
            false
        }
    }

    /// Retires a keeper pane's vault capability when the pane ends.
    ///
    /// The durable ownership record is the source, because a keeper pane outlives the daemon
    /// generation that spawned it: without it, a successor could never revoke a capability a
    /// predecessor minted.
    fn revoke_keeper_vault_capability(&self, session_id: &str) {
        #[cfg(unix)]
        if let Some(keeper) = self.keeper() {
            keeper.revoke_vault_capability(session_id);
        }
        #[cfg(not(unix))]
        let _ = session_id;
    }

    /// Settles a keeper pane whose output ended because its child exited.
    ///
    /// The pump drops the runtime's entries for such a pane before its channel closes (it ended on
    /// the keeper's `UNKNOWN_SESSION`), so `owns` being false here means the pane is over. Its vault
    /// capability is revoked first, because the durable record names the principal, and the record
    /// is dropped after, so the pane is neither listed, re-attached at the next start nor counted
    /// by the rollback gate. A pane the runtime still serves (a fenced or failing pump) keeps both.
    /// A pane inherited from a predecessor confirmed dead also leaves that predecessor's route, so
    /// its id is no longer sent to the dead socket and the listing can drop the predecessor.
    #[cfg(unix)]
    async fn settle_ended_keeper_pane(&self, session_id: &str) {
        let Some(keeper) = self.keeper() else {
            return;
        };
        if keeper.owns(session_id) {
            return;
        }
        let service = self.clone();
        let id = session_id.to_owned();
        let settled = ferryx_foundation::blocking::run_blocking(move || {
            service.revoke_keeper_vault_capability(&id);
            keeper.forget_ended_session(&id);
            Ok(())
        })
        .await;
        if let Err(error) = settled {
            tracing::warn!(session_id, %error, "an exited keeper pane was not settled");
        }
        crate::daemon::proxy::forget_ended_session_route(&self.legacy_routes, session_id).await;
    }

    /// The geometry the keeper recorded for a session when it spawned the child.
    ///
    /// The keeper's live status carries no size, so the durable ownership record is the only source
    /// a reattached session has. `None` when this daemon holds no keeper, the table is unreadable, or
    /// the record was written before sizes were recorded -- all cases where the caller's default is
    /// the honest answer.
    pub(crate) fn keeper_geometry(&self, session_id: &str) -> Option<(u16, u16)> {
        #[cfg(unix)]
        {
            self.keeper()?
                .ownership()
                .store()
                .load()
                .ok()?
                .sessions
                .get(session_id)
                .map(|record| (record.cols, record.rows))
                .filter(|(cols, rows)| *cols > 0 && *rows > 0)
        }
        #[cfg(not(unix))]
        {
            let _ = session_id;
            None
        }
    }

    pub(crate) fn set_paired_agent_sink(&self, sink: Arc<dyn super::remote::AgentStateSink>) {
        self.paired.set_agent_sink(sink);
    }

    pub fn remote(&self) -> &Arc<super::remote::RemoteRuntime> {
        &self.remote
    }

    /// Resource state of a daemon-owned process. Hibernated entries intentionally
    /// outlive PTY teardown so callers can distinguish suspension from never-spawned state.
    pub fn process_state(&self, session_id: &str) -> Option<SessionProcessState> {
        self.lifecycle.lock().state(session_id)
    }

    pub fn suspension_receipt(&self, session_id: &str) -> Option<super::ActuationReceipt> {
        self.get_session(session_id)
            .and_then(|session| session.suspension_receipt())
    }

    /// Generation-aware admission. The returned future must be awaited for delivery status.
    pub fn write_input_operation(
        &self,
        id: &str,
        generation: u64,
        data: Vec<u8>,
    ) -> Result<futures_util::future::BoxFuture<'static, Result<(), PtyError>>, PtyError> {
        if super::paired_runtime::Runtime::owns(id) {
            let pending = self.paired.write(id, generation, data)?;
            return Ok(Box::pin(async move {
                pending.await.map_err(PtyError::RemoteInput)
            }));
        }
        if self.remote.contains(id) {
            let pending = self
                .remote
                .write(id, generation, data)
                .map_err(|e| PtyError::Other(e.to_string()))?;
            return Ok(Box::pin(async move {
                pending.await.map_err(PtyError::RemoteInput)
            }));
        }
        // A keeper-owned session has no master here, so the write is the keeper's. It is a socket
        // round trip rather than a queue push -- the pool may wait 30 s for a permit and the verb
        // has its own deadline -- so it runs on a blocking worker and the returned future is what
        // reports delivery. Issuing it here synchronously pinned a reactor worker for the length of
        // that wait, which is what stalled output pumping and timers under concurrent input.
        //
        // Resolution stays synchronous: which owner serves the id is a map lookup, so an unknown id
        // still fails at call time with `SessionNotFound` exactly like the direct arm below.
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(id)) {
            let id = id.to_string();
            return Ok(Box::pin(async move {
                ferryx_foundation::blocking::run_blocking(move || {
                    keeper.write_input(&id, &data).map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                    })
                })
                .await
                .map_err(|error| PtyError::Other(error.to_string()))
            }));
        }
        // Resolve session synchronously so missing IDs fail immediately with SessionNotFound.
        let session = self
            .pty_manager
            .get_session(id)
            .ok_or_else(|| PtyError::SessionNotFound(id.to_string()))?;

        // Perform the write asynchronously off the Tokio worker thread to avoid blocking
        // the reactor when the PTY input queue is full.
        #[cfg(any(unix, windows))]
        {
            const MAX_CHUNK_SIZE: usize = 65536;
            Ok(Box::pin(async move {
                // Chunks are written strictly in order, each under the session's input gate.
                // The gate is re-taken per chunk, so a second connection writing to the same
                // session can interleave only at a 64 KiB boundary.
                for (index, chunk) in data.chunks(MAX_CHUNK_SIZE).enumerate() {
                    session
                        .write_input_cancellable(chunk)
                        .await
                        .map_err(|error| match error {
                            PtyError::InputError {
                                bytes_written,
                                message,
                            } => PtyError::InputError {
                                bytes_written: index * MAX_CHUNK_SIZE + bytes_written,
                                message,
                            },
                            error => error,
                        })?;
                }
                Ok(())
            }))
        }

        #[cfg(not(any(unix, windows)))]
        {
            Ok(Box::pin(async move {
                ferryx_foundation::task::spawn_blocking(move || session.write_input(&data))
                    .await
                    .map_err(|e| PtyError::Other(format!("PTY write task panicked: {e}")))?
            }))
        }
    }

    /// Allocates a server-owned paste identity. An absent identity is never recreated by a
    /// chunk or cancellation, including after eviction, expiry, or daemon handover.
    pub fn begin_paste(&self, id: &str) -> Result<String, PtyError> {
        if self.pty_manager.get_session(id).is_none() {
            // A keeper-owned session exists but has no local paste stream: `write_local_paste_chunk`
            // writes through a `PtySession`'s cancellable path, and the keeper socket offers no
            // equivalent. Saying "not found" for a session the keeper is serving would be false, so
            // the boundary is named instead.
            if self.keeper_serves(id) {
                return Err(PtyError::Other(
                    "Pastes are not supported for keeper-owned sessions".into(),
                ));
            }
            return Err(PtyError::SessionNotFound(id.to_string()));
        }
        self.pastes.begin(id)
    }

    /// Writes one chunk of the identified paste `paste_id`. Local PTY chunks run under the
    /// paste's cancellation token, so `cancel_paste` stops the chunk in flight and every later
    /// chunk is refused. Remote and paired sessions keep ordinary write semantics.
    pub async fn write_paste_chunk(
        &self,
        id: &str,
        generation: u64,
        paste_id: &str,
        data: Vec<u8>,
        final_chunk: bool,
    ) -> Result<(), PasteChunkError> {
        #[cfg(any(unix, windows))]
        {
            if !super::paired_runtime::Runtime::owns(id) && !self.remote.contains(id) {
                let session = self.pty_manager.get_session(id).ok_or_else(|| {
                    if self.keeper_serves(id) {
                        PasteChunkError::Failed(PtyError::Other(
                            "Pastes are not supported for keeper-owned sessions".into(),
                        ))
                    } else {
                        PasteChunkError::Failed(PtyError::SessionNotFound(id.to_string()))
                    }
                })?;
                return self
                    .write_local_paste_chunk(&session, id, paste_id, &data, final_chunk)
                    .await;
            }
        }
        let _ = (paste_id, final_chunk);
        self.write_input_operation(id, generation, data)
            .map_err(PasteChunkError::Failed)?
            .await
            .map_err(PasteChunkError::Failed)
    }

    #[cfg(any(unix, windows))]
    async fn write_local_paste_chunk(
        &self,
        session: &PtySession,
        id: &str,
        paste_id: &str,
        data: &[u8],
        final_chunk: bool,
    ) -> Result<(), PasteChunkError> {
        const MAX_CHUNK_SIZE: usize = 65536;
        let key = (id.to_string(), paste_id.to_string());
        let (token, progress, idle) = {
            let mut records = self.pastes.records.lock();
            PasteRegistry::prune(&mut records, MAX_PASTE_RECORDS);
            let record = records.get_mut(&key).ok_or(PasteChunkError::Unknown)?;
            record.touched = std::time::Instant::now();
            if record.cancel.is_cancelled() {
                return Err(PasteChunkError::Cancelled { bytes_written: 0 });
            }
            if record.completed || !*record.idle.borrow() {
                return Err(PasteChunkError::Failed(PtyError::InputError {
                    bytes_written: 0,
                    message: "PASTE_CHUNK_OUT_OF_ORDER".into(),
                }));
            }
            record.idle.send_replace(false);
            (
                record.cancel.clone(),
                Arc::clone(&record.accepted),
                record.idle.clone(),
            )
        };
        // Restores the idle flag even if this future is dropped, so a waiting cancel never
        // outlives its bound because of a vanished chunk. Byte accounting lives in `progress`.
        struct Settle<'a> {
            registry: &'a PasteRegistry,
            key: (String, String),
            done: bool,
            idle: watch::Sender<bool>,
        }
        impl Drop for Settle<'_> {
            fn drop(&mut self) {
                if let Some(record) = self.registry.records.lock().get_mut(&self.key) {
                    record.completed |= self.done;
                    record.touched = std::time::Instant::now();
                }
                self.idle.send_replace(true);
            }
        }
        let mut settle = Settle {
            registry: &self.pastes,
            key,
            done: false,
            idle,
        };
        let start = progress.load(std::sync::atomic::Ordering::Acquire);
        let in_request = || (progress.load(std::sync::atomic::Ordering::Acquire) - start) as usize;
        for chunk in data.chunks(MAX_CHUNK_SIZE) {
            match session.write_input_until(chunk, &token, &progress).await {
                Ok(()) => {}
                Err(super::session::InputStop::Cancelled { .. }) => {
                    return Err(PasteChunkError::Cancelled {
                        bytes_written: in_request(),
                    });
                }
                Err(super::session::InputStop::Failed(PtyError::InputError {
                    message, ..
                })) => {
                    return Err(PasteChunkError::Failed(PtyError::InputError {
                        bytes_written: in_request(),
                        message,
                    }));
                }
                Err(super::session::InputStop::Failed(error)) => {
                    return Err(PasteChunkError::Failed(error))
                }
            }
        }
        settle.done = final_chunk;
        Ok(())
    }

    /// Cancels the paste `paste_id` on `id`: the chunk in flight stops at its next await point
    /// and every later chunk is refused. An unknown paste remains unknown and cannot be
    /// written; its previous accepted count is unavailable. Never signals or flushes the tty.
    pub async fn cancel_paste(&self, id: &str, paste_id: &str) -> PasteCancelOutcome {
        let key = (id.to_string(), paste_id.to_string());
        let (found, mut idle, progress) = {
            let mut records = self.pastes.records.lock();
            let found = records.contains_key(&key);
            let Some(record) = records.get_mut(&key) else {
                return PasteCancelOutcome {
                    found: false,
                    bytes_written: 0,
                    settled: false,
                };
            };
            record.touched = std::time::Instant::now();
            record.cancel.cancel();
            (found, record.idle.subscribe(), Arc::clone(&record.accepted))
        };
        let settled = tokio::time::timeout(PASTE_CANCEL_SETTLE_BOUND, idle.wait_for(|idle| *idle))
            .await
            .is_ok_and(|result| result.is_ok());
        let bytes_written = progress.load(std::sync::atomic::Ordering::Acquire);
        PasteCancelOutcome {
            found,
            bytes_written,
            settled,
        }
    }

    pub fn resize_operation(
        &self,
        id: &str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> Result<super::remote::RemoteOperation, PtyError> {
        if super::paired_runtime::Runtime::owns(id) {
            return self.paired.resize(id, generation, cols, rows);
        }
        if self.remote.contains(id) {
            return self
                .remote
                .resize(id, generation, cols, rows)
                .map_err(|e| PtyError::Other(e.to_string()));
        }
        self.resize(id, cols, rows)?;
        Ok(Box::pin(async { Ok(()) }))
    }

    pub fn pty_manager(&self) -> &Arc<PtyManager> {
        &self.pty_manager
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_cwd_probe(
        &self,
        session_id: &str,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.pty_manager.try_acquire_cwd_probe(session_id)
    }

    pub fn output_hub(&self) -> &Arc<TerminalOutputHub> {
        &self.output_hub
    }

    pub fn spawn_shell(
        &self,
        cols: u16,
        rows: u16,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let (session_id, pty_rx) = self.pty_manager.spawn_shell(cols, rows)?;
        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    pub fn spawn_in_worktree(
        &self,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_manager: &WorktreeManager,
        worktree_path: &Path,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let (session_id, pty_rx) =
            self.pty_manager
                .spawn_in_worktree(cmd, cols, rows, worktree_manager, worktree_path)?;
        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    /// Spawn into a worktree already resolved by the caller, so the managed workspace id and
    /// canonical path are not looked up a second time through git.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_in_worktree_resolved(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        canonical_worktree: PathBuf,
        workspace_id: Option<String>,
        vault_env: Option<crate::terminal::pty::VaultSessionEnv>,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let (session_id, pty_rx) = self.pty_manager.spawn_in_worktree_resolved(
            session_id,
            cmd,
            cols,
            rows,
            canonical_worktree,
            workspace_id,
            vault_env,
        )?;
        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_in_worktree_resolved_with_pane_env(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        canonical_worktree: PathBuf,
        workspace_id: Option<String>,
        vault_env: Option<crate::terminal::pty::VaultSessionEnv>,
        pane_env: super::spawn_env::PaneEnvInputs,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let (session_id, pty_rx) = self.pty_manager.spawn_in_worktree_resolved_with_pane_env(
            session_id,
            cmd,
            cols,
            rows,
            canonical_worktree,
            workspace_id,
            vault_env,
            pane_env,
        )?;
        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    #[cfg(test)]
    pub(crate) fn spawn_resolved_with_id(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        context: super::pty::ResolvedSpawnContext,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let (session_id, pty_rx) = self
            .pty_manager
            .spawn_resolved_with_id(session_id, cmd, cols, rows, context)?;
        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    pub fn spawn_ssh(
        &self,
        host: &crate::ssh::SshHost,
        environment: &crate::ssh::runtime::RemoteEnvironment,
        remote_root: &str,
        cols: u16,
        rows: u16,
        state_endpoint: Option<&crate::ssh::state_bridge::StateEndpoint>,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        self.spawn_ssh_with_pane_env(
            host,
            environment,
            remote_root,
            cols,
            rows,
            state_endpoint,
            super::spawn_env::PaneEnvInputs::default(),
        )
    }

    /// Inputs contain remote staged paths, never paths from the local daemon.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_ssh_with_pane_env(
        &self,
        host: &crate::ssh::SshHost,
        environment: &crate::ssh::runtime::RemoteEnvironment,
        remote_root: &str,
        cols: u16,
        rows: u16,
        state_endpoint: Option<&crate::ssh::state_bridge::StateEndpoint>,
        mut pane_env: super::spawn_env::PaneEnvInputs,
    ) -> Result<(String, watch::Receiver<()>), PtyError> {
        let session_id = uuid::Uuid::new_v4().to_string();
        // With the integration turned off the pane gets no socket forward and no state endpoint.
        let agent_sock = crate::daemon::server::agent_state_socket_path();
        let has_sock = std::path::Path::new(&agent_sock).exists();
        let (agent_socket, state_endpoint) = crate::ssh::operations::integration_forwarding(
            self.pty_manager.agent_integration_enabled(),
            if has_sock { Some(&agent_sock) } else { None },
            state_endpoint,
        );
        let mut plan = crate::ssh::operations::shell_plan(
            host,
            environment,
            remote_root,
            &session_id,
            agent_socket,
            state_endpoint,
        )
        .map_err(|e| PtyError::Other(e.to_string()))?;
        pane_env.agent_integration_enabled = self.pty_manager.agent_integration_enabled();
        let windows = environment.platform == crate::ssh::runtime::RemotePlatform::Windows;
        let composed = super::spawn_env::compose_pane_env(&[], &pane_env, windows);
        if let Some(command) = plan.args.last_mut() {
            *command =
                ssh_command_with_pane_env(command, &composed.env, windows, environment.executor);
        }
        let mut cmd = CommandBuilder::new(&plan.program);
        cmd.args(&plan.args);
        for (key, value) in crate::ssh::password::environment(&plan.args)
            .map_err(|e| PtyError::Other(e.to_string()))?
        {
            cmd.env(key, value);
        }
        // No remote path is ever used as the local SSH process working directory.
        let pty_rx = self
            .pty_manager
            .spawn_with_id(session_id.clone(), cmd, cols, rows)?;

        Ok(self.register_output(session_id, pty_rx, cols, rows))
    }

    fn register_output(
        &self,
        session_id: String,
        mut pty_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        cols: u16,
        rows: u16,
    ) -> (String, watch::Receiver<()>) {
        self.lifecycle.lock().mark_running(session_id.clone());
        drop(self.output_hub.register_session(&session_id));
        self.output_hub.record_initial_size(&session_id, cols, rows);
        // A local PTY: this daemon owns OSC 7501 and unattached VT query replies.
        self.output_hub.enable_program_status(&session_id);
        self.output_hub.enable_daemon_query_replies(&session_id);

        let (lifecycle_tx, lifecycle_rx) = watch::channel(());
        // Spawn output pump task from PTY reader to OutputHub
        let output_hub = Arc::clone(&self.output_hub);
        let reply_service = self.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let session_id_clone = session_id.clone();
        let publish_ack = self.pty_manager.take_publish_ack(&session_id);
        ferryx_foundation::task::spawn(async move {
            let _lifecycle_tx = lifecycle_tx;
            pump_output(
                &reply_service,
                &session_id_clone,
                &mut pty_rx,
                publish_ack.as_ref(),
            )
            .await;
            crate::terminal::metrics::clear_pty_read_timestamps(&session_id_clone);
            end_output(&output_hub, &session_id_clone);
            let mut registry = lifecycle.lock();
            if registry.state(&session_id_clone) != Some(SessionProcessState::Hibernated) {
                registry.remove(&session_id_clone);
            }
        });

        (session_id, lifecycle_rx)
    }

    /// Drains an ADOPTED session's PTY output into the hub.
    ///
    /// A handover transfers the PTY master to the successor, which adopts the session and gets a
    /// fresh output receiver. That receiver must be held and pumped for as long as the child runs:
    /// the lifecycle watcher treats a closed receiver as "the owner went away" and closes the
    /// session, which kills the very child the handover was supposed to preserve. Unlike
    /// `register_output`, the hub state is already present (the predecessor's snapshot was
    /// imported during adoption), so this must not register the session again or record a new
    /// initial size.
    #[cfg(unix)]
    pub(crate) fn pump_adopted_output(
        &self,
        session_id: String,
        mut pty_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) {
        // The imported mirror was seeded muted; from here on it answers like a fresh session.
        self.output_hub.enable_program_status(&session_id);
        self.output_hub.enable_daemon_query_replies(&session_id);
        let output_hub = Arc::clone(&self.output_hub);
        let reply_service = self.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let publish_ack = self.pty_manager.take_publish_ack(&session_id);
        ferryx_foundation::task::spawn(async move {
            pump_output(
                &reply_service,
                &session_id,
                &mut pty_rx,
                publish_ack.as_ref(),
            )
            .await;
            crate::terminal::metrics::clear_pty_read_timestamps(&session_id);
            end_output(&output_hub, &session_id);
            let mut registry = lifecycle.lock();
            if registry.state(&session_id) != Some(SessionProcessState::Hibernated) {
                registry.remove(&session_id);
            }
        });
    }

    /// Records that a recovered session's history begins **mid-stream**, so a later attach is told
    /// its first byte is not the session's first byte.
    ///
    /// Unlike a keeper seam ([`TerminalOutputHub::publish_gap`]) this publishes no seam: the missed prefix was never in this
    /// hub, so there is no splice to show a reader, and inserting seam text would shift every later
    /// byte off the keeper offset axis a checkpoint is named against.
    pub fn mark_history_gap(&self, session_id: &str) -> bool {
        self.output_hub.mark_history_gap(session_id)
    }

    pub fn attach(
        &self,
        session_id: &str,
    ) -> Result<(Vec<u8>, broadcast::Receiver<OutputChunk>), PtyError> {
        if !self.list_sessions().contains(&session_id.to_string())
            && !self.output_hub.has_session(session_id)
        {
            return Err(PtyError::SessionNotFound(session_id.to_string()));
        }

        self.output_hub
            .subscribe(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))
    }

    pub fn attach_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<SessionAttachment, PtyError> {
        if !self.list_sessions().contains(&session_id.to_string())
            && !self.output_hub.has_session(session_id)
        {
            return Err(PtyError::SessionNotFound(session_id.to_string()));
        }

        self.output_hub
            .subscribe_with_sequence(session_id, after_sequence)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))
    }

    /// Ranges variant of [`Self::attach_with_sequence`]: history segments are described as
    /// byte offsets into the snapshot's flat history so callers can build wire segments
    /// without an intermediate full materialization of segment bytes.
    pub fn attach_with_sequence_ranges(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<(SessionAttachment, Vec<HistoryRange>), PtyError> {
        let (attachment, ranges, _ownership) =
            self.attach_with_sequence_ranges_for_owner(session_id, after_sequence, false)?;
        Ok((attachment, ranges))
    }

    pub(crate) fn attach_with_sequence_ranges_for_owner(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        claim_native_owner: bool,
    ) -> Result<
        (
            SessionAttachment,
            Vec<HistoryRange>,
            super::output_hub::AttachedQueryOwnership,
        ),
        PtyError,
    > {
        if !self.list_sessions().contains(&session_id.to_string())
            && !self.output_hub.has_session(session_id)
        {
            return Err(PtyError::SessionNotFound(session_id.to_string()));
        }

        self.output_hub
            .subscribe_with_screen_mirror_for_owner(session_id, after_sequence, claim_native_owner)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))
    }

    /// Attaches to a session while snapshotting remote generation under the remote state lock.
    ///
    /// For remote sessions, this holds the entry's state lock while taking the hub snapshot,
    /// guaranteeing that the generation and history snapshot are atomically consistent and
    /// cannot race a concurrent reconnect/retry advancing generation.
    pub fn attach_remote_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<(SessionAttachment, Option<u64>), PtyError> {
        if self.remote.contains(session_id) {
            let (attachment, generation) = self
                .remote
                .attach_snapshot_with_generation(session_id, after_sequence)
                .map_err(|_| PtyError::SessionNotFound(session_id.to_string()))?;
            Ok((attachment, Some(generation)))
        } else {
            let attachment = self.attach_with_sequence(session_id, after_sequence)?;
            Ok((attachment, None))
        }
    }

    /// Ranges variant of [`Self::attach_remote_with_sequence`]: returns history segment
    /// byte offsets alongside the attachment so the daemon wire build can slice the flat
    /// snapshot directly instead of cloning materialized segment buffers.
    pub fn attach_remote_with_sequence_ranges(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<(SessionAttachment, Vec<HistoryRange>, Option<u64>), PtyError> {
        let (attachment, ranges, generation, _ownership) =
            self.attach_remote_with_sequence_ranges_for_owner(session_id, after_sequence, false)?;
        Ok((attachment, ranges, generation))
    }

    pub(crate) fn attach_remote_with_sequence_ranges_for_owner(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        claim_native_owner: bool,
    ) -> Result<
        (
            SessionAttachment,
            Vec<HistoryRange>,
            Option<u64>,
            super::output_hub::AttachedQueryOwnership,
        ),
        PtyError,
    > {
        if self.remote.contains(session_id) {
            let (attachment, ranges, generation, ownership) = self
                .remote
                .attach_snapshot_with_generation_ranges_for_owner(
                    session_id,
                    after_sequence,
                    claim_native_owner,
                )
                .map_err(|_| PtyError::SessionNotFound(session_id.to_string()))?;
            Ok((attachment, ranges, Some(generation), ownership))
        } else {
            let (attachment, ranges, ownership) = self.attach_with_sequence_ranges_for_owner(
                session_id,
                after_sequence,
                claim_native_owner,
            )?;
            Ok((attachment, ranges, None, ownership))
        }
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), PtyError> {
        if self.remote.contains(session_id) || super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Remote input requires write_input_operation and a generation".into(),
            ));
        }
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            return run_keeper_io(|| {
                keeper
                    .write_input(session_id, data)
                    .map_err(|error| PtyError::Other(error.to_string()))
            });
        }
        self.pty_manager.write_input(session_id, data)
    }

    /// [`Self::write_input`] for a caller that is **already** on a blocking worker, so the keeper
    /// verb must not ask the executor to hand that worker off again.
    ///
    /// The OSC 7501 reply path is the one such caller: it answers a query from an output pump on a
    /// dedicated blocking task, and a second hand-off there would only queue the reply behind other
    /// blocking work. Off unix there is no keeper, so this is the direct PTY write.
    pub(crate) fn write_input_off_reactor(
        &self,
        session_id: &str,
        data: &[u8],
    ) -> Result<(), PtyError> {
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            return keeper
                .write_input(session_id, data)
                .map_err(|error| PtyError::Other(error.to_string()));
        }
        self.pty_manager.write_input(session_id, data)
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        if super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Paired resize requires a controller generation".into(),
            ));
        }
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            run_keeper_io(|| {
                keeper
                    .resize(session_id, cols, rows)
                    .map_err(|error| PtyError::Other(error.to_string()))
            })?;
            self.output_hub.record_resize(session_id, cols, rows);
            return Ok(());
        }
        self.pty_manager.resize(session_id, cols, rows)?;
        // Single choke point for ALL resize callers (daemon request arm, remote gateway):
        // every PTY resize must leave a ledger marker or segmented replay misattributes
        // post-resize bytes to the previous width.
        self.output_hub.record_resize(session_id, cols, rows);
        Ok(())
    }

    pub fn signal(&self, session_id: &str, signal: TerminalSignal) -> Result<(), PtyError> {
        if super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Paired signal requires a controller generation".into(),
            ));
        }
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            return run_keeper_io(|| {
                keeper
                    .signal(session_id, signal)
                    .map_err(|error| PtyError::Other(error.to_string()))
            });
        }
        self.pty_manager.signal(session_id, signal)
    }

    pub async fn detach_session(&self, session_id: &str) -> Result<(), PtyError> {
        if super::paired_runtime::Runtime::owns(session_id) {
            self.paired
                .detach(session_id)
                .await
                .map_err(PtyError::Other)?;
            self.output_hub.remove_session(session_id);
            self.lifecycle.lock().remove(session_id);
            return Ok(());
        }
        Err(PtyError::Other(
            "Session detach is supported only for paired sessions".into(),
        ))
    }

    pub async fn close_session(&self, session_id: &str) -> Result<(), PtyError> {
        self.pastes.forget_session(session_id);
        if super::paired_runtime::Runtime::owns(session_id) {
            self.paired
                .detach(session_id)
                .await
                .map_err(PtyError::Other)?;
            self.output_hub.remove_session(session_id);
            self.lifecycle.lock().remove(session_id);
            return Ok(());
        }
        if self.remote.contains(session_id) {
            return self
                .remote
                .close(session_id)
                .await
                .map_err(|e| PtyError::Other(e.to_string()));
        }
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            return self
                .close_keeper_session(keeper, session_id, Arc::new(|| Ok(())))
                .await;
        }
        let result = self.pty_manager.close_session(session_id).await;
        if result.is_ok() {
            self.output_hub.remove_session(session_id);
            self.lifecycle.lock().remove(session_id);
        }
        result
    }

    pub async fn hibernate_session(&self, session_id: &str) -> Result<(), PtyError> {
        if self.remote.contains(session_id) || super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Session hibernation is supported only for local PTYs".into(),
            ));
        }
        // Refused before anything is mutated: the code below marks the session hibernated and drops
        // its hub entry, and the `pty_manager.close_session` that follows can only fail for a
        // keeper-owned session (no master here) -- which would leave a live keeper session with no
        // hub and a hibernated lifecycle record, invisible to attach for the rest of its life.
        if self.keeper_serves(session_id) {
            return Err(PtyError::Other(
                "Session hibernation is not supported for keeper-owned sessions".into(),
            ));
        }
        self.pastes.forget_session(session_id);
        self.lifecycle
            .lock()
            .mark_hibernated(session_id.to_string());
        self.output_hub.remove_session(session_id);
        match self.pty_manager.close_session(session_id).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.pty_manager.get_session(session_id).is_some() {
                    self.lifecycle.lock().mark_running(session_id.to_string());
                } else {
                    self.lifecycle.lock().remove(session_id);
                }
                Err(error)
            }
        }
    }

    pub async fn suspend_session(&self, session_id: &str) -> Result<(), PtyError> {
        if self.remote.contains(session_id) || super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Session suspend is supported only for local PTYs".into(),
            ));
        }
        if self.keeper_serves(session_id) {
            return Err(PtyError::Other(
                "Session suspend is not supported for keeper-owned sessions".into(),
            ));
        }
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.into()))?;
        let target = ferryx_foundation::blocking::run_blocking(move || {
            session
                .suspension_target()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| PtyError::Other(error.to_string()))?;
        self.suspend_verified_session(session_id, target)
            .await
            .map(|_| ())
    }

    pub async fn suspend_verified_session(
        &self,
        session_id: &str,
        target: super::SuspensionTarget,
    ) -> Result<super::ActuationReceipt, PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.into()))?;
        let receipt = ferryx_foundation::blocking::run_blocking(move || {
            let actual = session
                .suspension_target()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            let receipt = actuate_suspension(&actual, &target, super::stop_for_owned_suspension)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            session.set_suspension_receipt(Some(receipt.clone()));
            Ok(receipt)
        })
        .await
        .map_err(|error| PtyError::Other(error.to_string()))?;
        self.lifecycle.lock().mark_suspended(session_id.to_string());
        Ok(receipt)
    }

    pub async fn resume_owned_session(
        &self,
        session_id: &str,
        target: super::SuspensionTarget,
    ) -> Result<(), PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.into()))?;
        ferryx_foundation::blocking::run_blocking(move || {
            let actual = session
                .suspension_target()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            if actual != target {
                return Err(ferryx_foundation::ipc_error::IpcError::internal(
                    super::SuspensionError::IdentityMismatch { pid: target.pid },
                ));
            }
            auto_resume_suspension(&target, super::classify_stop_source, super::resume_owned)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            session.set_suspension_receipt(None);
            Ok(())
        })
        .await
        .map_err(|error| PtyError::Other(error.to_string()))?;
        self.lifecycle.lock().mark_running(session_id);
        Ok(())
    }

    pub async fn resume_session(&self, session_id: &str) -> Result<(), PtyError> {
        if self.remote.contains(session_id) || super::paired_runtime::Runtime::owns(session_id) {
            return Err(PtyError::Other(
                "Session resume is supported only for local PTYs".into(),
            ));
        }
        if self.keeper_serves(session_id) {
            return Err(PtyError::Other(
                "Session resume is not supported for keeper-owned sessions".into(),
            ));
        }
        let manager = self.pty_manager.clone();
        let id = session_id.to_owned();
        ferryx_foundation::blocking::run_blocking(move || {
            manager
                .signal(&id, TerminalSignal::Continue)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| PtyError::Other(error.to_string()))?;
        if let Some(session) = self.get_session(session_id) {
            session.set_suspension_receipt(None);
        }
        self.lifecycle.lock().mark_running(session_id.to_string());
        Ok(())
    }

    pub(crate) async fn close_machine_session(
        &self,
        session_id: &str,
        authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<(), PtyError> {
        self.pastes.forget_session(session_id);
        // A session the keeper holds has no `PtySession` here, so the direct close below finds
        // nothing and reports success while the keeper's child keeps running. Route it to the
        // keeper first.
        #[cfg(unix)]
        if let Some(keeper) = self.keeper().filter(|_| self.keeper_owns(session_id)) {
            authorize().map_err(PtyError::Other)?;
            return self
                .close_keeper_session(keeper, session_id, authorize)
                .await;
        }
        self.pty_manager
            .close_authorized(session_id, std::time::Duration::from_secs(5), authorize)
            .await?;
        self.output_hub.remove_session(session_id);
        self.lifecycle.lock().remove(session_id);
        Ok(())
    }

    /// Ends a keeper-owned session's child. The keeper keeps its runtime entry (and `keeper_owns`
    /// stays true) unless the child is proven gone, so a failure here leaves the session addressable.
    ///
    /// `authorize` is checked again after the keeper connection pool admits the close, right
    /// before `KILL`, like the direct path's `close_authorized` re-checks before its SIGKILL: the
    /// pool wait can last 30 s, and a revocation inside it must still stop the kill.
    #[cfg(unix)]
    async fn close_keeper_session(
        &self,
        keeper: Arc<crate::daemon::keeper_session::KeeperRuntime>,
        session_id: &str,
        authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<(), PtyError> {
        let id = session_id.to_string();
        ferryx_foundation::blocking::run_blocking(move || {
            keeper.close_authorized(&id, &*authorize).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            })
        })
        .await
        .map_err(|error| PtyError::Other(error.to_string()))?;
        self.revoke_keeper_vault_capability(session_id);
        self.output_hub.remove_session(session_id);
        self.lifecycle.lock().remove(session_id);
        Ok(())
    }

    pub fn list_sessions(&self) -> Vec<String> {
        let mut sessions = self.pty_manager.list_sessions();
        #[cfg(unix)]
        if let Some(keeper) = self.keeper() {
            sessions.extend(keeper.owned_sessions());
        }
        sessions.extend(self.remote.list());
        sessions.extend(self.paired.list());
        sessions
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<PtySession>> {
        self.pty_manager.get_session(session_id)
    }

    /// Live identity of every session, kept separate from list_sessions registration IDs.
    /// Blocking (reads kernel process start time); callers must use run_blocking.
    pub fn describe_live_sessions(&self) -> Vec<crate::daemon::protocol::LiveSessionInfo> {
        let mut out = Vec::new();
        for id in self.pty_manager.list_sessions() {
            let Some(session) = self.pty_manager.get_session(&id) else {
                continue;
            };
            let start = session
                .suspension_target()
                .ok()
                .and_then(|t| t.started_at_unix_ms);
            out.push(local_live_info(
                id,
                session.pid(),
                start,
                session.is_reader_finished(),
            ));
        }
        for id in self.remote.list() {
            let Some(details) = self.remote.details(&id) else {
                continue;
            };
            out.push(remote_live_info(id, details.state, details.pid));
        }
        for id in self.paired.list() {
            // The host-reported pid and the actor's transport/exit state; never a local pid.
            let Some(live) = self.paired.live_state(&id) else {
                continue;
            };
            out.push(crate::daemon::protocol::LiveSessionInfo::remote(
                crate::daemon::protocol::LiveSessionKind::Paired,
                id,
                live.remote_pid,
                live.reader_open,
                live.connected,
            ));
        }
        #[cfg(unix)]
        if let Some(keeper) = self.keeper() {
            for status in keeper.statuses() {
                // The keeper holds the master, so a reader is open for as long as the keeper's
                // status exists. Reporting `reader_finished = true` claimed every live keeper
                // session had a dead reader, i.e. `reader_open: false` while it was running.
                out.push(local_live_info(
                    status.session_id,
                    Some(status.pid),
                    keeper_start_time_ms(status.process_start_time),
                    false,
                ));
            }
        }
        out
    }
}

/// A keeper status reports the child's start time in epoch microseconds; `local_child_start_time` is
/// epoch milliseconds, so the conversion happens here, at the keeper boundary.
#[cfg(unix)]
pub(crate) fn keeper_start_time_ms(start_time_us: Option<u64>) -> Option<u64> {
    start_time_us.map(|micros| micros / 1000)
}

pub(crate) fn local_live_info(
    id: String,
    pid: Option<u32>,
    start_time: Option<u64>,
    reader_finished: bool,
) -> crate::daemon::protocol::LiveSessionInfo {
    crate::daemon::protocol::LiveSessionInfo::local(id, pid, start_time, !reader_finished)
}

pub(crate) fn remote_live_info(
    id: String,
    state: super::remote::RemoteConnectionState,
    pid: Option<crate::ssh::bridge::RemotePid>,
) -> crate::daemon::protocol::LiveSessionInfo {
    use super::remote::RemoteConnectionState as S;
    let connected = matches!(state, S::Connected);
    let reader_open = matches!(state, S::Connected | S::Reconnecting);
    crate::daemon::protocol::LiveSessionInfo::remote(
        crate::daemon::protocol::LiveSessionKind::Ssh,
        id,
        pid,
        reader_open,
        connected,
    )
}

#[cfg(test)]
mod paste_cancel_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_keeps_receipt_when_session_record_is_removed() {
        let service = TerminalService::default();
        let record = PasteRecord::new();
        record
            .accepted
            .store(17, std::sync::atomic::Ordering::Release);
        record.idle.send_replace(false);
        let idle = record.idle.clone();
        service
            .pastes
            .records
            .lock()
            .insert(("s".into(), "p".into()), record);
        let mut cancel = Box::pin(service.cancel_paste("s", "p"));
        assert!(matches!(
            futures_util::poll!(cancel.as_mut()),
            std::task::Poll::Pending
        ));
        service.pastes.forget_session("s");
        idle.send_replace(true);
        assert_eq!(
            cancel.await,
            PasteCancelOutcome {
                found: true,
                bytes_written: 17,
                settled: true
            }
        );
    }

    #[tokio::test]
    async fn cancel_before_first_chunk_refuses_the_whole_paste_without_touching_ordinary_input() {
        let service = TerminalService::default();
        let outcome = service.cancel_paste("no-such-session", "p-early").await;
        assert_eq!(
            outcome,
            PasteCancelOutcome {
                found: false,
                bytes_written: 0,
                settled: false
            }
        );
        // Unknown IDs cannot create records, so a later chunk cannot restart them.
        let key = ("no-such-session".to_string(), "p-early".to_string());
        assert!(!service.pastes.records.lock().contains_key(&key));
        service.pastes.forget_session("no-such-session");
        assert!(
            service.pastes.records.lock().is_empty(),
            "close must drop the session's records"
        );
    }

    #[test]
    fn registry_is_bounded_and_never_drops_an_in_flight_paste() {
        let mut records = std::collections::HashMap::new();
        let busy = PasteRecord::new();
        busy.idle.send_replace(false);
        records.insert(("s".to_string(), "busy".to_string()), busy);
        for index in 0..MAX_PASTE_RECORDS + 50 {
            records.insert(
                ("s".to_string(), format!("idle-{index}")),
                PasteRecord::new(),
            );
            PasteRegistry::prune(&mut records, MAX_PASTE_RECORDS);
        }
        assert!(records.len() <= MAX_PASTE_RECORDS);
        assert!(records.contains_key(&("s".to_string(), "busy".to_string())));
    }

    #[test]
    fn registry_lookup_at_capacity_preserves_registered_pastes() {
        let registry = PasteRegistry::default();
        let ids: Vec<_> = (0..MAX_PASTE_RECORDS)
            .map(|_| registry.begin("s").unwrap())
            .collect();
        let mut records = registry.records.lock();
        PasteRegistry::prune(&mut records, MAX_PASTE_RECORDS);
        assert_eq!(records.len(), MAX_PASTE_RECORDS);
        for id in ids {
            assert!(records.contains_key(&("s".into(), id)));
        }
    }

    #[test]
    fn registry_refuses_registration_when_every_slot_is_in_flight() {
        let registry = PasteRegistry::default();
        for _ in 0..MAX_PASTE_RECORDS {
            let id = registry.begin("s").unwrap();
            registry
                .records
                .lock()
                .get(&("s".into(), id))
                .unwrap()
                .idle
                .send_replace(false);
        }
        assert!(matches!(
            registry.begin("s"),
            Err(PtyError::InputError {
                bytes_written: 0,
                ..
            })
        ));
        assert_eq!(registry.records.lock().len(), MAX_PASTE_RECORDS);
    }

    /// A handover export must not snapshot the hub while chunks the reader already took off the
    /// master still wait in the output channel: the successor would continue the sequence from the
    /// snapshot and reuse the numbers of those chunks. `yes` keeps the channel busy, so the export
    /// below runs with chunks in flight; once it returns, the hub has published nothing past the
    /// snapshot and nothing is left to publish.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_export_snapshot_holds_every_chunk_the_reader_already_sent() {
        let service = TerminalService::default();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exec yes"]);
        let (id, rx) = service.pty_manager().spawn(cmd, 80, 24).unwrap();
        let (_id, _lifecycle) = service.register_output(id.clone(), rx, 80, 24);
        let session = service.get_session(&id).unwrap();
        let hub = service.output_hub();
        let (_history, mut chunks) = hub.subscribe(&id).expect("hub session");
        // A lag also proves output was published: `yes` can fill the channel before this recv.
        let first = chunks.recv().await;
        assert!(
            !matches!(first, Err(broadcast::error::RecvError::Closed)),
            "the pump publishes output"
        );

        let export = service
            .pty_manager()
            .export_session_off_runtime(&id)
            .await
            .expect("export");
        let snapshot = export.hub_snapshot.as_ref().expect("hub snapshot");
        assert!(
            session.await_output_published(std::time::Duration::ZERO),
            "chunks left unpublished after the export"
        );
        assert_eq!(
            hub.session_next_sequence(&id),
            Some(snapshot.next_sequence),
            "the hub published chunks the snapshot does not hold"
        );

        drop(export);
        service.pty_manager().resume_paused_readers();
        service.close_session(&id).await.unwrap();
    }

    /// A handover export waits for the reader to park and for the pump to publish, and both run as
    /// tasks on the runtime that spawned the session. Here an export starts on every worker of that
    /// runtime at the same moment (each worker is held at a rendezvous until all of them hold one),
    /// so no worker is left over for the readers and pumps unless the export waits off the workers.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exports_on_every_worker_at_once_still_let_the_readers_publish() {
        const WORKERS: usize = 2;
        const BOUND: std::time::Duration = std::time::Duration::from_secs(30);
        let service = Arc::new(TerminalService::default());
        let mut ids = Vec::new();
        let mut held = Vec::new();
        for _ in 0..WORKERS {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", "exec yes"]);
            let (id, rx) = service.pty_manager().spawn(cmd, 80, 24).unwrap();
            let (_id, lifecycle) = service.register_output(id.clone(), rx, 80, 24);
            let (_history, mut chunks) = service.output_hub().subscribe(&id).expect("hub session");
            // A lag also proves output was published: `yes` can fill the channel before this recv.
            let first = tokio::time::timeout(BOUND, chunks.recv())
                .await
                .expect("the pump publishes output in time");
            assert!(
                !matches!(first, Err(broadcast::error::RecvError::Closed)),
                "the pump publishes output"
            );
            held.push((lifecycle, chunks));
            ids.push(id);
        }

        // A blocking rendezvous: a worker that reaches it stays there until every export task has
        // a worker of its own, so all workers enter the export together.
        let arrived = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
        let exports: Vec<_> = ids
            .iter()
            .cloned()
            .map(|id| {
                let service = Arc::clone(&service);
                let arrived = Arc::clone(&arrived);
                tokio::spawn(async move {
                    {
                        let (count, all_here) = &*arrived;
                        let mut count = count.lock();
                        *count += 1;
                        all_here.notify_all();
                        let deadline = std::time::Instant::now() + BOUND;
                        while *count < WORKERS {
                            assert!(
                                !all_here.wait_until(&mut count, deadline).timed_out(),
                                "every export task reaches its own worker"
                            );
                        }
                    }
                    service.pty_manager().export_session_off_runtime(&id).await
                })
            })
            .collect();

        let hub = service.output_hub();
        for (id, export) in ids.iter().zip(exports) {
            let export = tokio::time::timeout(BOUND, export)
                .await
                .expect("the export finishes")
                .expect("the export task completes")
                .expect("the export parks the reader and publishes its output");
            let snapshot = export.hub_snapshot.as_ref().expect("hub snapshot");
            let session = service.get_session(id).unwrap();
            assert!(
                session.await_output_published(std::time::Duration::ZERO),
                "chunks left unpublished after the export"
            );
            assert_eq!(hub.session_next_sequence(id), Some(snapshot.next_sequence));
        }

        service.pty_manager().resume_paused_readers();
        for id in &ids {
            service.close_session(id).await.unwrap();
        }
    }

    /// The exit cleanup drops each session's lifecycle record, so spawn/exit churn leaves none.
    #[tokio::test]
    async fn exited_sessions_leave_no_lifecycle_records() {
        let service = TerminalService::default();
        for cycle in 0..1_000 {
            let (output, rx) = tokio::sync::mpsc::channel(1);
            let (_id, mut ended) =
                service.register_output(format!("exit-cycle-{cycle}"), rx, 80, 24);
            drop(output);
            tokio::time::timeout(std::time::Duration::from_secs(5), ended.changed())
                .await
                .expect("the exit cleanup runs")
                .expect_err("the pump drops its lifecycle sender once the session ends");
        }
        assert_eq!(service.lifecycle.lock().len(), 0);
    }

    /// Close of a still-running local session tears it down and leaves no lifecycle record behind.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_running_session_removes_its_lifecycle_record() {
        let service = TerminalService::default();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exec sleep 600"]);
        let (id, rx) = service.pty_manager().spawn(cmd, 80, 24).unwrap();
        let (_id, mut ended) = service.register_output(id.clone(), rx, 80, 24);
        assert_eq!(
            service.process_state(&id),
            Some(SessionProcessState::Running)
        );

        service.close_session(&id).await.unwrap();
        assert!(service.get_session(&id).is_none());
        assert_eq!(service.process_state(&id), None);
        tokio::time::timeout(std::time::Duration::from_secs(10), ended.changed())
            .await
            .expect("the output pump ends after close")
            .expect_err("the pump drops its lifecycle sender once the session ends");
        assert_eq!(service.lifecycle.lock().len(), 0);
    }

    #[cfg(target_os = "linux")]
    async fn await_marker(
        rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
        marker: &str,
    ) -> Option<String> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut seen = Vec::new();
            while let Some(chunk) = rx.recv().await {
                seen.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&seen).into_owned();
                if text.contains(marker) {
                    return Some(text);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    /// Drives `paste` only on its own wakeups until it is parked on a master the kernel reports
    /// unwritable (the tty input queue is full): `Ok(None)`, or until it finishes: `Ok(Some(out))`.
    #[cfg(target_os = "linux")]
    async fn drive_until_parked<F>(
        paste: &mut std::pin::Pin<Box<F>>,
        master_fd: i32,
    ) -> Result<Option<F::Output>, ()>
    where
        F: std::future::Future,
    {
        use std::task::Poll;
        let writable = || {
            let mut probe = libc::pollfd {
                fd: master_fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one initialized pollfd; the session keeps the fd alive for the call.
            (unsafe { libc::poll(&mut probe, 1, 0) }) > 0 && probe.revents & libc::POLLOUT != 0
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            std::future::poll_fn(|cx| match paste.as_mut().poll(cx) {
                Poll::Ready(out) => Poll::Ready(Some(out)),
                Poll::Pending if !writable() => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }),
        )
        .await
        .map_err(|_| ())
    }

    /// Raw (non-canonical, ISIG off) program that does not read until released. The pending
    /// paste is cancelled server-side with an exact count, a late chunk of it is refused, and an
    /// ordinary 0x03 byte then reaches the program as data, unchanged.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_mode_paste_cancel_reports_exact_bytes_and_never_resumes_later_chunks() {
        let fixture = tempfile::tempdir().unwrap();
        let release = fixture.path().join("release");
        let path = std::ffi::CString::new(release.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a valid NUL-terminated string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let service = TerminalService::default();
        let mut cmd = portable_pty::CommandBuilder::new("python3");
        cmd.args(["-c", "import os,sys,termios\na=termios.tcgetattr(0)\na[3]&=~(termios.ICANON|termios.ECHO|termios.ISIG|termios.IEXTEN)\na[0]&=~(termios.IXON|termios.ICRNL)\ntermios.tcsetattr(0,termios.TCSANOW,a)\nf=os.open(sys.argv[1],os.O_RDWR)\nprint('READY',flush=True)\nos.read(f,1)\nx=y=o=0\nwhile True:\n b=os.read(0,65536)\n if not b: break\n i=b.find(b'\\x03')\n p=b if i<0 else b[:i]\n x+=p.count(b'x'); y+=p.count(b'y'); o+=len(p)-p.count(b'x')-p.count(b'y')\n if i>=0:\n  print('COUNT=%d Y=%d OTHER=%d CTRL=1' % (x,y,o),flush=True)\n  break\n"]);
        cmd.arg(release.as_os_str());
        let (id, mut output) = service.pty_manager().spawn(cmd, 80, 24).unwrap();
        let session = service.get_session(&id).unwrap();
        let ready = await_marker(&mut output, "READY").await.is_some();
        let master_fd = session.raw_master_fd().expect("master fd");
        const TOTAL: usize = 300 * 1024;

        let paste_service = service.clone();
        let paste_id = id.clone();
        let registered = service.begin_paste(&id).unwrap();
        let writing = registered.clone();
        let mut paste = Box::pin(async move {
            paste_service
                .write_paste_chunk(&paste_id, 0, &writing, vec![b'x'; TOTAL], true)
                .await
        });
        let parked = if ready {
            drive_until_parked(&mut paste, master_fd).await
        } else {
            Err(())
        };
        let parked_ok = matches!(parked, Ok(None));
        let (result, outcome) = if parked_ok {
            tokio::join!(paste.as_mut(), service.cancel_paste(&id, &registered))
        } else {
            drop(paste);
            (
                Err(PasteChunkError::Failed(PtyError::Other(
                    "paste was not parked".into(),
                ))),
                service.cancel_paste(&id, &registered).await,
            )
        };
        let late = service
            .write_paste_chunk(&id, 0, &registered, vec![b'y'; 16], false)
            .await;
        service.pastes.forget_session(&id);
        let evicted = service
            .write_paste_chunk(&id, 0, &registered, vec![b'y'; 16], false)
            .await;
        let released = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(release)?
                .write_all(b"g")
        })
        .await
        .unwrap();
        let control = session.write_input_cancellable(&[0x03]).await;
        let report = await_marker(&mut output, "CTRL=1").await;
        service.close_session(&id).await.unwrap();

        assert!(ready, "fixture never configured raw input");
        assert!(
            parked_ok,
            "paste must be parked on the full PTY input queue"
        );
        let outcome_bytes = outcome.bytes_written as usize;
        assert!(outcome.found && outcome.settled, "{outcome:?}");
        assert!(outcome_bytes > 0 && outcome_bytes < TOTAL, "{outcome:?}");
        match result {
            Err(PasteChunkError::Cancelled { bytes_written }) => {
                assert_eq!(bytes_written, outcome_bytes)
            }
            other => panic!("pending chunk must stop as cancelled: {other:?}"),
        }
        assert!(
            matches!(late, Err(PasteChunkError::Cancelled { bytes_written: 0 })),
            "{late:?}"
        );
        assert!(
            matches!(evicted, Err(PasteChunkError::Unknown)),
            "{evicted:?}"
        );
        released.unwrap();
        assert!(
            control.is_ok(),
            "ordinary control byte after cancellation: {control:?}"
        );
        let report = report.expect("program reports what it received");
        let line = report
            .lines()
            .find(|line| line.contains("COUNT="))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(line, format!("COUNT={outcome_bytes} Y=0 OTHER=0 CTRL=1"));
    }

    /// Canonical program with ISIG on that never reads stdin: an ordinary Ctrl+C byte after the
    /// paste still raises SIGINT. Measured on Linux (pty-steady-full.log), a canonical tty never
    /// fills: the line discipline accepts and drops input past its line limit, so the paste
    /// normally completes and this checks plain kernel ISIG. The full-queue signal path is
    /// covered by the raw-mode native paste test; if a kernel does park the paste, the accepted
    /// count must match between the chunk result and the cancel reply.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_mode_ctrl_c_reaches_program_after_a_paste() {
        let service = TerminalService::default();
        let mut cmd = portable_pty::CommandBuilder::new("python3");
        cmd.args(["-c", "import signal,sys,termios\na=termios.tcgetattr(0)\na[3]=(a[3]|termios.ICANON|termios.ISIG)&~termios.ECHO\ntermios.tcsetattr(0,termios.TCSANOW,a)\nsignal.signal(signal.SIGINT,lambda *_:(print('GOT_INT',flush=True),sys.exit(0)))\nprint('READY',flush=True)\nsignal.pause()\n"]);
        let (id, mut output) = service.pty_manager().spawn(cmd, 80, 24).unwrap();
        let session = service.get_session(&id).unwrap();
        let ready = await_marker(&mut output, "READY").await.is_some();
        let master_fd = session.raw_master_fd().expect("master fd");
        const TOTAL: usize = 300 * 1024;

        let paste_service = service.clone();
        let paste_id = id.clone();
        let registered = service.begin_paste(&id).unwrap();
        let writing = registered.clone();
        let mut paste = Box::pin(async move {
            paste_service
                .write_paste_chunk(&paste_id, 0, &writing, vec![b'x'; TOTAL], true)
                .await
        });
        let parked = if ready {
            drive_until_parked(&mut paste, master_fd).await
        } else {
            Err(())
        };
        let parked_ok = parked.is_ok();
        let (result, outcome) = match parked {
            Ok(None) => tokio::join!(paste.as_mut(), service.cancel_paste(&id, &registered)),
            Ok(Some(done)) => (done, service.cancel_paste(&id, &registered).await),
            Err(()) => {
                drop(paste);
                (
                    Err(PasteChunkError::Failed(PtyError::Other(
                        "paste stalled".into(),
                    ))),
                    service.cancel_paste(&id, &registered).await,
                )
            }
        };
        let control = session.write_input_cancellable(&[0x03]).await;
        let interrupted = if control.is_ok() {
            await_marker(&mut output, "GOT_INT").await
        } else {
            None
        };
        service.close_session(&id).await.unwrap();

        assert!(ready, "fixture never announced READY");
        assert!(
            parked_ok,
            "paste neither parked nor finished within the bound"
        );
        assert!(outcome.found && outcome.settled, "{outcome:?}");
        match result {
            Ok(()) => assert_eq!(outcome.bytes_written as usize, TOTAL),
            Err(PasteChunkError::Cancelled { bytes_written }) => {
                assert_eq!(bytes_written as u64, outcome.bytes_written)
            }
            Err(other) => panic!("unexpected paste failure: {other:?}"),
        }
        assert!(control.is_ok(), "Ctrl+C byte write failed: {control:?}");
        assert!(
            interrupted.is_some(),
            "canonical program never received SIGINT"
        );
    }
}

#[cfg(test)]
mod live_session_tests {
    use super::*;
    use crate::daemon::protocol::LiveSessionKind;
    use crate::ssh::bridge::RemotePid;
    use crate::terminal::remote::RemoteConnectionState;

    #[test]
    fn exited_local_pty_reports_reader_closed() {
        let info = local_live_info("l".into(), Some(10), Some(5), true);
        assert!(!info.reader_open);
        assert!(!info.connected);
        assert_eq!(info.kind, LiveSessionKind::Local);
        assert_eq!(info.local_child_pid, Some(10));
        let live = local_live_info("l".into(), Some(10), Some(5), false);
        assert!(live.reader_open);
    }

    #[test]
    fn disconnected_remote_entry_reports_not_connected() {
        for state in [
            RemoteConnectionState::Disconnected,
            RemoteConnectionState::Expired,
            RemoteConnectionState::Reconnecting,
        ] {
            let info = remote_live_info("r".into(), state, Some(RemotePid(77)));
            assert!(!info.connected, "{state:?}");
            assert_eq!(info.remote_pid, Some(77));
            assert_eq!(info.local_child_pid, None);
        }
        let connected = remote_live_info(
            "r".into(),
            RemoteConnectionState::Connected,
            Some(RemotePid(77)),
        );
        assert!(connected.connected && connected.reader_open);
        assert_eq!(connected.kind, LiveSessionKind::Ssh);
    }

    #[cfg(unix)]
    #[test]
    fn a_keeper_status_start_time_reaches_the_wire_in_milliseconds() {
        // The keeper answers in epoch microseconds; the wire field is epoch milliseconds.
        let info = local_live_info(
            "k".into(),
            Some(10),
            keeper_start_time_ms(Some(1_700_000_000_000_123)),
            false,
        );
        assert_eq!(info.local_child_start_time, Some(1_700_000_000_000));
        assert_eq!(keeper_start_time_ms(None), None);
    }

    #[tokio::test]
    async fn waiting_reads_are_published_together_in_order() {
        let service = TerminalService::default();
        let mut output = service.output_hub.register_session("batched");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        for byte in [b'a', b'b', b'c'] {
            tx.try_send(vec![byte; 1024]).unwrap();
        }
        tx.try_send(vec![b'd'; PUBLISH_BATCH_BYTES]).unwrap();
        drop(tx);
        pump_output(&service, "batched", &mut rx, None).await;

        let first = output.try_recv().unwrap();
        assert_eq!(
            first.bytes.to_vec(),
            [[b'a'; 1024], [b'b'; 1024], [b'c'; 1024]].concat()
        );
        let second = output.try_recv().unwrap();
        assert_eq!(second.bytes.to_vec(), vec![b'd'; PUBLISH_BATCH_BYTES]);
        assert!(output.try_recv().is_err());
    }
}

#[cfg(all(test, unix))]
mod keeper_install_tests {
    use super::*;
    use crate::daemon::keeper_session::{
        CheckpointCadence, KeeperOwnership, KeeperRuntime, KeeperSessionHost, OwnershipStore,
    };

    fn keeper_runtime(dir: &std::path::Path) -> Arc<KeeperRuntime> {
        let ownership = Arc::new(KeeperOwnership::new(
            OwnershipStore::at(dir.join("pty-ownership.json")),
            CheckpointCadence::default(),
        ));
        Arc::new(KeeperRuntime::new(KeeperSessionHost::new(dir), ownership))
    }

    #[test]
    fn a_service_without_an_installed_keeper_owns_every_session_directly() {
        let service = TerminalService::default();
        assert!(service.keeper().is_none());
        assert!(!service.keeper_owns("any-session"));
        assert!(service.list_sessions().is_empty());
        assert!(service.describe_live_sessions().is_empty());
    }

    #[test]
    fn a_live_keeper_session_reports_its_reader_open() {
        // F-R2-missed-1: `describe_live_sessions` built keeper entries with
        // `reader_finished = true`, so every running keeper session reported `reader_open: false`.
        // The defect lived in `describe_live_sessions`, which chose that literal, so this drives
        // the production path instead of calling `local_live_info` with the corrected argument: a
        // regression at that call site must fail here.
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        let keeper = keeper_runtime(dir.path());
        keeper.install_status_for_test(crate::daemon::keeper_session::KeeperSessionStatus {
            session_id: "k".into(),
            epoch: 9,
            parser_reset_required: false,
            sequence_offset: 512,
            pid: 10,
            process_start_time: Some(1_700_000_000_000_000),
        });
        service.install_keeper(Arc::clone(&keeper));

        let live = service.describe_live_sessions();
        let info = live
            .iter()
            .find(|info| info.backend_id == "k")
            .expect("the keeper status is reported as a live session");
        assert!(info.reader_open, "a live keeper session has an open reader");
        assert!(
            info.connected,
            "a local session is connected exactly while its reader runs"
        );
        assert_eq!(info.local_child_pid, Some(10));
        assert_eq!(
            info.local_child_start_time,
            Some(1_700_000_000_000),
            "the keeper's microsecond start time reaches the wire as milliseconds"
        );
    }

    #[test]
    fn an_installed_keeper_claims_only_the_sessions_it_holds() {
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        service.install_keeper(keeper_runtime(dir.path()));

        assert!(service.keeper().is_some());
        assert!(!service.keeper_owns("unstarted-session"));
        assert!(!service
            .list_sessions()
            .contains(&"unstarted-session".to_string()));
        assert!(service.describe_live_sessions().is_empty());
    }

    #[test]
    fn a_checkpoint_the_hub_cannot_import_is_a_refusal_not_a_silent_no_op() {
        // F-R2-02: `restore_checkpoint` only logged, so the pump queued the post-checkpoint suffix
        // onto parser state that never saw the checkpoint and then committed that incomplete state
        // over the good one. The error is what refuses the attach.
        let service = TerminalService::default();
        let refused = service
            .restore_checkpoint("never-registered", b"not json at all")
            .expect_err("a checkpoint that does not deserialize must be refused");
        assert!(
            refused.contains("never-registered"),
            "the refusal names the session: {refused}"
        );
        // A second, distinct failure source: bytes that are valid JSON but not a snapshot.
        assert!(
            service
                .restore_checkpoint("never-registered", b"{}")
                .is_err(),
            "a JSON value that is not a snapshot is refused, not applied as an empty state"
        );
    }

    #[tokio::test]
    async fn a_recovered_keeper_pump_answers_program_status_queries() {
        // F-R3-07: a recovered keeper session never opted into program status, so the mirror kept
        // `program_status: None` for the session's whole life and every report the child sent was
        // discarded. The opt-in lives in `pump_keeper_output`, so this drives the pump with real
        // query bytes on its own channel: deleting the `enable_program_status` call there leaves
        // the mirror opted out and the assertion below fails.
        use crate::daemon::keeper_session::KeeperOutput;
        const QUERY: &[u8] = b"\x1b]7501;?\x1b\\";

        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        service.install_keeper(keeper_runtime(dir.path()));
        let hub = service.output_hub();

        let (tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(8);
        service.pump_keeper_output("recovered-1", rx, false);
        // Subscribed before any byte is queued: registration is synchronous inside the pump, so
        // this receiver cannot miss the chunk the pump publishes below.
        let (attachment, _ranges) = service
            .attach_with_sequence_ranges("recovered-1", None)
            .expect("the pump registered the hub");

        tx.send(KeeperOutput::Bytes {
            offset: 0,
            data: QUERY.to_vec(),
        })
        .await
        .expect("the pump is still reading");
        let mut receiver = attachment.receiver;
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv())
            .await
            .expect("the pump forwards the query within the bound")
            .expect("the pump published a chunk");
        assert_eq!(
            chunk.bytes.as_ref(),
            QUERY,
            "the pump published exactly the bytes the keeper sent"
        );

        // The mirror is opted in, so a query reaching it now produces a reply. This is the state
        // `pump_keeper_output` is responsible for; without its `enable_program_status` call the
        // replies are empty and the child never hears an answer.
        let (_chunk, replies) = hub
            .publish_with_replies("recovered-1", QUERY.to_vec(), None)
            .expect("the session is registered");
        assert!(
            replies
                .iter()
                .any(|reply| reply.starts_with(b"\x1b]7501;?:")),
            "a recovered keeper session answers its program status query: {replies:?}"
        );
    }

    #[tokio::test]
    async fn a_recovered_keeper_pump_registers_its_hub_as_beginning_midstream() {
        // F-R2-03: a recovery whose prefix was skipped or whose keeper dropped bytes must register
        // a hub that reports an incomplete history. The registration and the mark both happen
        // synchronously, before the drain task exists, so a reader attaching immediately is told
        // the history has a hole rather than being served a seamless-looking splice.
        use crate::daemon::keeper_session::KeeperOutput;
        let service = TerminalService::default();
        let (_tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(8);
        service.pump_keeper_output("gapped-1", rx, true);
        let (attachment, _ranges) = service
            .attach_with_sequence_ranges("gapped-1", None)
            .expect("the pump registered the hub");
        assert!(
            attachment.snapshot.history_incomplete,
            "a recovery with a skipped prefix or a gap must not report a complete history"
        );
    }

    #[tokio::test]
    async fn a_machine_close_of_a_keeper_session_ends_it_through_the_keeper() {
        // A paired `closeSession` goes through `close_machine_session`, which only asked the direct
        // PTY map. A keeper-routed spawn (the macOS default) has no `PtySession`, so the close found
        // nothing, reported success and left the keeper's child running; the caller then answered
        // OPERATION_OUTCOME_UNKNOWN and every relay run leaked a shell.
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let uid = unsafe { libc::getuid() };
        let endpoint =
            ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
        let listener = endpoint.bind().expect("bind the keeper socket");
        let server = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
            "machine-close-test",
        ));
        let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(server, uid));
        std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));

        let keeper = keeper_runtime(dir.path());
        let spawner = Arc::clone(&keeper);
        let (_record, _output) = tokio::task::spawn_blocking(move || {
            spawner.spawn(&crate::daemon::keeper_session::KeeperSpawnSpec {
                session_id: "machine-close-1".into(),
                argv: vec!["/bin/sh".into(), "-c".into(), "exec cat".into()],
                env: Vec::new(),
                cwd: None,
                cols: 80,
                rows: 24,
                request_id: "machine-close-1-spawn".into(),
            })
        })
        .await
        .expect("spawn worker")
        .expect("the keeper spawns the session");
        let service = TerminalService::default();
        service.install_keeper(Arc::clone(&keeper));
        assert!(service.keeper_serves("machine-close-1"));
        assert!(
            service.get_session("machine-close-1").is_none(),
            "no direct PtySession backs it"
        );

        let refused = service
            .close_machine_session(
                "machine-close-1",
                Arc::new(|| Err("UNAUTHORIZED".to_string())),
            )
            .await;
        assert!(refused.is_err(), "a revoked caller cannot close it");
        assert!(
            service.keeper_serves("machine-close-1"),
            "a refused close leaves it running"
        );

        service
            .close_machine_session("machine-close-1", Arc::new(|| Ok(())))
            .await
            .expect("the keeper ends the session");
        assert!(
            !service.keeper_serves("machine-close-1"),
            "the keeper only drops its entry once the child is gone"
        );
        assert!(keeper.status("machine-close-1").is_none());
    }

    #[tokio::test]
    async fn a_keeper_close_revoked_while_it_waits_for_a_connection_does_not_kill() {
        // The keeper path authorized once and then waited for a pooled keeper connection, which can
        // take the pool's full 30 s; a revocation inside that wait still let the KILL through. The
        // direct path re-checks right before SIGKILL, and so must the keeper path.
        const ID: &str = "machine-close-revoked";
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let uid = unsafe { libc::getuid() };
        let endpoint =
            ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
        let listener = endpoint.bind().expect("bind the keeper socket");
        let server = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
            "machine-close-revoked-test",
        ));
        let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(server, uid));
        std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));

        let host = KeeperSessionHost::new(dir.path());
        let pool = Arc::clone(host.pool());
        let keeper = Arc::new(KeeperRuntime::new(
            host,
            Arc::new(KeeperOwnership::new(
                OwnershipStore::at(dir.path().join("pty-ownership.json")),
                CheckpointCadence::default(),
            )),
        ));
        let spawner = Arc::clone(&keeper);
        let (_record, _output) = tokio::task::spawn_blocking(move || {
            spawner.spawn(&crate::daemon::keeper_session::KeeperSpawnSpec {
                session_id: ID.into(),
                argv: vec!["/bin/sh".into(), "-c".into(), "exec cat".into()],
                env: Vec::new(),
                cwd: None,
                cols: 80,
                rows: 24,
                request_id: "machine-close-revoked-spawn".into(),
            })
        })
        .await
        .expect("spawn worker")
        .expect("the keeper spawns the session");
        let service = TerminalService::default();
        service.install_keeper(Arc::clone(&keeper));
        assert!(service.keeper_serves(ID));
        let pid = keeper
            .status(ID)
            .expect("the keeper reports the session")
            .pid;

        // Hold every pooled connection, so the close passes its up-front check and then waits.
        let capacity = pool.capacity();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let mut releases = Vec::new();
        let mut holders = Vec::new();
        for _ in 0..capacity {
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            releases.push(release_tx);
            let pool = Arc::clone(&pool);
            let held_tx = held_tx.clone();
            holders.push(std::thread::spawn(move || {
                pool.with_permit(|| {
                    held_tx.send(()).expect("report the held permit");
                    // Ends when the test drops the sender.
                    let _ = release_rx.recv();
                })
                .expect("a pool permit");
            }));
        }
        tokio::task::spawn_blocking(move || {
            for _ in 0..capacity {
                held_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("every pooled connection is held");
            }
        })
        .await
        .expect("permit watcher");

        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (checked_tx, mut checked_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = {
            let revoked = Arc::clone(&revoked);
            Arc::new(move || {
                if revoked.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("UNAUTHORIZED".to_string());
                }
                let _ = checked_tx.send(());
                Ok(())
            })
        };
        // Revoke only once the close has passed its up-front check, then free the pool.
        let revoke = async {
            checked_rx
                .recv()
                .await
                .expect("the close passed its up-front check");
            revoked.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(releases);
        };
        let (closed, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(service.close_machine_session(ID, authorize), revoke)
        })
        .await
        .expect("the close settles once a connection is free");

        assert!(
            closed.is_err(),
            "a close revoked while it waited must not report success"
        );
        assert!(
            service.keeper_serves(ID),
            "the refused close leaves the session served"
        );
        assert!(keeper.status(ID).is_some());
        assert_eq!(
            unsafe { libc::kill(pid as libc::pid_t, 0) },
            0,
            "the child (pid {pid}) is still alive"
        );
        tokio::task::spawn_blocking(move || {
            for holder in holders {
                holder.join().expect("permit holder");
            }
        })
        .await
        .expect("permit holders joined");

        service
            .close_machine_session(ID, Arc::new(|| Ok(())))
            .await
            .expect("an authorized close still ends it");
        assert!(keeper.status(ID).is_none());
    }

    /// Review of b8af53a1e, finding 1: a pane inherited from a predecessor that has since died
    /// stayed on the dead predecessor's route after it exited here, so its id was still routed to
    /// the dead socket and the listing could never drop the predecessor.
    #[tokio::test]
    async fn an_exited_inherited_pane_leaves_the_dead_predecessors_route() {
        use std::os::unix::fs::PermissionsExt;
        let runtime_dir = tempfile::Builder::new()
            .prefix("fxip")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(runtime_dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        // A predecessor socket named for a pid that has exited, left on disk as a refused endpoint.
        let mut predecessor = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = predecessor.id();
        predecessor.wait().unwrap();
        let socket = runtime_dir.path().join(format!("legacy-{pid}-1.sock"));
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let keeper_dir = tempfile::tempdir().expect("isolated keeper directory");
        let service = Arc::new(TerminalService::default());
        service.install_keeper(keeper_runtime(keeper_dir.path()));
        let router = crate::daemon::proxy::SessionRouter::new(Arc::clone(&service));
        let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
            socket,
            vec!["inherited".into()],
        ));
        router.add_legacy_peer(Arc::clone(&peer));

        // The pump already dropped the runtime entries of the exited pane, so the keeper no longer
        // owns it.
        service.settle_ended_keeper_pane("inherited").await;

        assert!(
            !peer.contains_session("inherited"),
            "the exited pane is still on the dead predecessor's route"
        );
        assert!(router.find_legacy_peer_for_session("inherited").is_none());
        router.list_sessions().await;
        assert!(
            router.legacy_peers().is_empty(),
            "a dead predecessor routing nothing is still polled"
        );
    }
}

fn actuate_suspension(
    actual: &super::SuspensionTarget,
    requested: &super::SuspensionTarget,
    stop: impl FnOnce(
        &super::SuspensionTarget,
    ) -> Result<super::ActuationReceipt, super::SuspensionError>,
) -> Result<super::ActuationReceipt, super::SuspensionError> {
    if actual != requested {
        return Err(super::SuspensionError::IdentityMismatch { pid: requested.pid });
    }
    let receipt = stop(requested)?;
    if receipt.pid != actual.pid
        || receipt.incarnation != actual.incarnation
        || receipt.source != super::SuspensionSource::FerryxOwned
    {
        return Err(super::SuspensionError::IdentityMismatch { pid: requested.pid });
    }
    Ok(receipt)
}

pub(crate) fn auto_resume_suspension(
    target: &super::SuspensionTarget,
    classify: impl FnOnce(
        &super::SuspensionTarget,
    ) -> Result<super::SuspensionSource, super::SuspensionError>,
    resume: impl FnOnce(&super::SuspensionTarget) -> Result<(), super::SuspensionError>,
) -> Result<(), super::SuspensionError> {
    match classify(target)? {
        super::SuspensionSource::FerryxOwned => resume(target),
        super::SuspensionSource::External | super::SuspensionSource::Unknown => {
            Err(super::SuspensionError::NotOwned { pid: target.pid })
        }
    }
}
#[cfg(test)]
mod preparation_tests {
    use super::*;

    fn suspension_target() -> super::super::SuspensionTarget {
        super::super::SuspensionTarget {
            pid: 42,
            incarnation: "spawn-incarnation".into(),
            started_at_unix_ms: Some(100),
        }
    }

    #[test]
    fn pane_liveness_suspension_receipt_only_on_successful_actuation() {
        let target = suspension_target();
        let failure = actuate_suspension(&target, &target, |_| {
            Err(super::super::SuspensionError::NotOwned { pid: 42 })
        });
        assert!(failure.is_err());
        let receipt = super::super::ActuationReceipt {
            pid: 42,
            incarnation: target.incarnation.clone(),
            source: super::super::SuspensionSource::FerryxOwned,
            actuated_at_unix_ms: 200,
            stop_observed: true,
            guarantee: super::super::StopGuarantee::IdentityBoundObservedStop,
        };
        assert_eq!(
            actuate_suspension(&target, &target, |_| Ok(receipt.clone())).unwrap(),
            receipt
        );
    }

    #[test]
    fn pane_liveness_suspension_external_stop_never_auto_resumed() {
        let target = suspension_target();
        let resumed = std::cell::Cell::new(false);
        let result = auto_resume_suspension(
            &target,
            |_| Ok(super::super::SuspensionSource::External),
            |_| {
                resumed.set(true);
                Ok(())
            },
        );
        assert!(matches!(
            result,
            Err(super::super::SuspensionError::NotOwned { .. })
        ));
        assert!(!resumed.get());
    }

    #[test]
    fn pane_liveness_suspension_identity_mismatch_refused_before_actuation() {
        let actual = suspension_target();
        let mut requested = actual.clone();
        requested.incarnation = "replacement".into();
        let actuated = std::cell::Cell::new(false);
        let result = actuate_suspension(&actual, &requested, |_| {
            actuated.set(true);
            Err(super::super::SuspensionError::NotOwned { pid: 42 })
        });
        assert!(matches!(
            result,
            Err(super::super::SuspensionError::IdentityMismatch { .. })
        ));
        assert!(!actuated.get());
    }
    #[tokio::test]
    async fn preparation_resolved_spawn_context_and_probe_permit_lifetime() {
        let service = TerminalService::default();
        let spawning = service.clone();
        let (root, spawned) = ferryx_foundation::blocking::run_blocking(move || {
            let root = tempfile::tempdir().unwrap();
            let cwd = root.path().join("nested");
            std::fs::create_dir(&cwd).unwrap();
            let mut command = if cfg!(windows) {
                let mut command = CommandBuilder::new("cmd.exe");
                command.args(["/D", "/Q", "/K"]);
                command
            } else {
                CommandBuilder::new("/bin/sh")
            };
            command.env("FERRYX_WORKSPACE_ID", "foreign-daemon-identity");
            let context = super::super::pty::ResolvedSpawnContext {
                root: root.path().to_owned(),
                cwd,
                managed_workspace_id: None,
            };
            let spawned = spawning.spawn_resolved_with_id(
                uuid::Uuid::new_v4().to_string(),
                command,
                80,
                24,
                context,
            );
            Ok((root, spawned))
        })
        .await
        .unwrap();
        let (id, _lifecycle) = spawned.unwrap();
        let permit = service.try_acquire_cwd_probe(&id);
        let acquired = permit.is_some();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(std::time::Duration::from_secs(5))
        });
        let entered = tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx).await;
        let busy = service.try_acquire_cwd_probe(&id).is_none();
        let ownership = service
            .get_session(&id)
            .and_then(|session| session.worktree_path());
        let close = service.close_session(&id).await;
        let removed = service.try_acquire_cwd_probe(&id).is_none();
        let released = release_tx.send(());
        let joined = worker.await;
        assert!(close.is_ok(), "{close:?}");
        assert!(matches!(entered, Ok(Ok(()))));
        assert!(released.is_ok());
        assert!(matches!(joined, Ok(Ok(()))));
        assert!(acquired && busy && removed);
        assert_eq!(ownership.as_deref(), Some(root.path()));
        assert!(service.try_acquire_cwd_probe("missing").is_none());
    }

    #[tokio::test]
    async fn preparation_cold_path_does_not_discover_login_path() {
        let service = TerminalService::default();
        let (legacy_entered_tx, legacy_entered_rx) = tokio::sync::oneshot::channel();
        let (legacy_release_tx, legacy_release_rx) = std::sync::mpsc::channel();
        let legacy = tokio::task::spawn_blocking(move || {
            let entered = std::sync::Mutex::new(Some(legacy_entered_tx));
            let release = std::sync::Mutex::new(legacy_release_rx);
            super::super::shell::with_path_discovery(
                Arc::new(move || {
                    entered.lock().unwrap().take().unwrap().send(()).unwrap();
                    release
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    Vec::new()
                }),
                super::super::shell::legacy_search_paths,
            )
        });
        let entered =
            tokio::time::timeout(std::time::Duration::from_secs(5), legacy_entered_rx).await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let git_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let git_counted = git_calls.clone();
        let spawning = service.clone();
        let setup = ferryx_foundation::blocking::run_blocking(move || {
            let root = tempfile::tempdir().unwrap();
            let result = super::super::shell::with_path_discovery(
                Arc::new(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Vec::new()
                }),
                || {
                    crate::worktree::git::with_git_observer(
                        Arc::new(move |_, _| {
                            git_counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }),
                        || {
                            let command = super::super::shell::resolve_ordinary_shell_command(
                                Some(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }),
                            )?;
                            spawning.spawn_resolved_with_id(
                                uuid::Uuid::new_v4().to_string(),
                                command,
                                80,
                                24,
                                super::super::pty::ResolvedSpawnContext {
                                    root: root.path().to_owned(),
                                    cwd: root.path().to_owned(),
                                    managed_workspace_id: None,
                                },
                            )
                        },
                    )
                },
            );
            Ok((root, result))
        })
        .await;
        let close = match &setup {
            Ok((_, Ok((id, _)))) => service.close_session(id).await,
            _ => Ok(()),
        };
        let released = legacy_release_tx.send(());
        let joined = legacy.await;
        assert!(matches!(entered, Ok(Ok(()))));
        assert!(released.is_ok() && joined.is_ok());
        assert!(close.is_ok(), "{close:?}");
        assert!(matches!(setup, Ok((_, Ok(_)))), "{setup:?}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(git_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn windows_input_operation_uses_cancellable_native_writer() {
        struct RejectedBlockingWriter;
        impl std::io::Write for RejectedBlockingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("blocking input writer was used"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let service = TerminalService::default();
        let root = tempfile::tempdir().unwrap();
        let mut command = portable_pty::CommandBuilder::new("cmd.exe");
        command.args(["/D", "/Q", "/K"]);
        let (id, _output) = service
            .spawn_resolved_with_id(
                uuid::Uuid::new_v4().to_string(),
                command,
                80,
                24,
                super::super::pty::ResolvedSpawnContext {
                    root: root.path().to_owned(),
                    cwd: root.path().to_owned(),
                    managed_workspace_id: None,
                },
            )
            .expect("spawn isolated input fixture");
        service
            .get_session(&id)
            .unwrap()
            .set_writer_for_test(Box::new(RejectedBlockingWriter));

        let result = service
            .write_input_operation(&id, 0, b"\r".to_vec())
            .expect("admit input")
            .await;
        let closed = service.close_session(&id).await;
        assert!(closed.is_ok(), "{closed:?}");
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn regression_local_pty_create_6_fast_exit_keeps_output_for_the_first_attach() {
        let service = TerminalService::default();
        let root = tempfile::tempdir().unwrap();
        let mut command = portable_pty::CommandBuilder::new(if cfg!(windows) {
            std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into())
        } else {
            "/bin/sh".into()
        });
        if cfg!(windows) {
            command.args(["/D", "/Q", "/K"]);
        } else {
            command.arg("-c");
            command.arg("echo quick_exit_output; exit 0");
        }
        let context = super::super::pty::ResolvedSpawnContext {
            root: root.path().to_owned(),
            cwd: root.path().to_owned(),
            managed_workspace_id: None,
        };
        let (id, mut output_pump) = service
            .spawn_resolved_with_id(uuid::Uuid::new_v4().to_string(), command, 80, 24, context)
            .expect("spawn fast exiting command");
        #[cfg(windows)]
        {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let (initial_snapshot, mut output) = service
                .output_hub()
                .observe_for_test(&id)
                .expect("observe spawned session output without attaching");
            let mut accumulated = initial_snapshot;
            let mut dsr_answers = 0usize;
            let mut command_sent = false;
            tokio::time::timeout_at(deadline, async {
                loop {
                    while let Some(query_start) =
                        accumulated.windows(4).position(|w| w == b"\x1b[6n")
                    {
                        accumulated.drain(..query_start + 4);
                        dsr_answers += 1;
                        if !command_sent {
                            command_sent = true;
                            service
                                .write_input(&id, b"echo quick_exit_ou^tput&exit 0\r")
                                .expect("run and exit fixture command");
                        }
                    }
                    if accumulated
                        .windows(b"quick_exit_output".len())
                        .any(|w| w == b"quick_exit_output")
                    {
                        break;
                    }
                    let chunk = output
                        .recv()
                        .await
                        .expect("PTY output broadcast remains open");
                    accumulated.extend_from_slice(&chunk.bytes);
                }
                assert!(dsr_answers > 0, "ConPTY did not issue a DSR query");
                let _ = tokio::time::timeout_at(deadline, output_pump.changed())
                    .await
                    .expect("the command's output ended within the shared drain bound");
            })
            .await
            .expect("ConPTY handshake, command output, and pump completion within one drain bound");
        }
        #[cfg(not(windows))]
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), output_pump.changed())
            .await
            .expect("the command's output ended");

        let (snapshot, mut stream) = service
            .attach(&id)
            .expect("the first attach after a fast exit still sees the output");
        let text = String::from_utf8_lossy(&snapshot);
        assert!(
            text.contains("quick_exit_output"),
            "snapshot lost the exited command's output: {text}"
        );
        // The stream of an ended session is already over, and the session is gone afterwards.
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv()).await,
            Ok(Err(broadcast::error::RecvError::Closed))
        ));
        assert!(!service.output_hub.has_session(&id));
        assert!(service.attach(&id).is_err());
    }

    #[tokio::test]
    async fn unattached_session_dsr_query_writes_exactly_one_cpr_and_hands_off_to_native() {
        struct RecordingWriter {
            tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        }
        impl std::io::Write for RecordingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.tx.send(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let service = TerminalService::default();
        let root = tempfile::tempdir().unwrap();
        let mut command = portable_pty::CommandBuilder::new(if cfg!(windows) {
            std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into())
        } else {
            "/bin/sh".into()
        });
        if cfg!(windows) {
            command.args(["/D", "/Q", "/K", "echo DSR_READY"]);
        } else {
            command.args(["-c", "printf 'DSR_READY\\r\\n'; exec tail -f /dev/null"]);
        }
        let context = super::super::pty::ResolvedSpawnContext {
            root: root.path().to_owned(),
            cwd: root.path().to_owned(),
            managed_workspace_id: None,
        };
        let (id, _output_pump) = service
            .spawn_resolved_with_id(uuid::Uuid::new_v4().to_string(), command, 80, 24, context)
            .expect("spawn quiet session");

        // Wait until the child produces output without any native surface attached. On Windows
        // ConPTY this also proves the daemon answered ConPTY's startup ESC[6n] automatically.
        let (mut seen, mut observed_rx) = service
            .output_hub()
            .observe_for_test(&id)
            .expect("observe spawned session");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !seen.windows(b"DSR_READY".len()).any(|w| w == b"DSR_READY") {
                let chunk = observed_rx
                    .recv()
                    .await
                    .expect("session output remains open");
                seen.extend_from_slice(&chunk.bytes);
            }
        })
        .await
        .expect("child reached ready state without native surface");
        drop(observed_rx);

        let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel();
        service
            .get_session(&id)
            .expect("session exists")
            .set_writer_for_test(Box::new(RecordingWriter { tx: write_tx }));

        // Non-native (e.g. web/grid) attach leaves daemon in charge of VT queries.
        let (_web_attach, _ranges, web_ownership) = service
            .attach_with_sequence_ranges_for_owner(&id, None, false)
            .expect("non-native attach");
        assert_eq!(
            web_ownership.ownership,
            crate::daemon::protocol::VtQueryOwnership::Host
        );

        let (_chunk, replies) = service
            .output_hub()
            .publish_with_replies(&id, b"\x1b[6n".to_vec(), None)
            .expect("publish unattached DSR");
        assert_eq!(replies.len(), 1, "expected exactly one CPR: {replies:?}");
        assert!(
            replies[0].starts_with(b"\x1b[") && replies[0].ends_with(b"R"),
            "unexpected CPR payload: {:?}",
            replies[0]
        );
        let expected_cpr = replies[0].clone();
        spawn_program_status_replies(&service, &id, replies);
        let written = tokio::time::timeout(std::time::Duration::from_secs(5), write_rx.recv())
            .await
            .expect("CPR written to PTY within timeout")
            .expect("writer channel open");
        assert_eq!(written, expected_cpr);

        // Native surface attach claims live VT query ownership so daemon stops replying.
        let (native_attach, _ranges, native_ownership) = service
            .attach_with_sequence_ranges_for_owner(&id, None, true)
            .expect("native attach");
        assert_eq!(
            native_ownership.ownership,
            crate::daemon::protocol::VtQueryOwnership::ClientLiveOnly
        );
        assert!(
            native_attach
                .snapshot
                .history
                .windows(4)
                .any(|w| w == b"\x1b[6n"),
            "startup DSR remains in history for native client replay"
        );
        let (_chunk, native_replies) = service
            .output_hub()
            .publish_with_replies(&id, b"\x1b[6n".to_vec(), None)
            .expect("publish live DSR while native attached");
        assert!(
            native_replies.is_empty(),
            "daemon must not duplicate VT query replies while native surface owns session: {native_replies:?}"
        );

        // Detaching the native surface returns VT query ownership to the daemon.
        drop(native_ownership);
        let (_chunk, post_detach_replies) = service
            .output_hub()
            .publish_with_replies(&id, b"\x1b[6n".to_vec(), None)
            .expect("publish DSR after native detach");
        assert_eq!(
            post_detach_replies.len(),
            1,
            "expected exactly one post-detach CPR: {post_detach_replies:?}"
        );
        assert!(
            post_detach_replies[0].starts_with(b"\x1b[") && post_detach_replies[0].ends_with(b"R"),
            "unexpected post-detach CPR payload: {:?}",
            post_detach_replies[0]
        );
        let expected_post_cpr = post_detach_replies[0].clone();
        spawn_program_status_replies(&service, &id, post_detach_replies);
        let written_after_detach =
            tokio::time::timeout(std::time::Duration::from_secs(5), write_rx.recv())
                .await
                .expect("post-detach CPR written to PTY within timeout")
                .expect("writer channel open");
        assert_eq!(written_after_detach, expected_post_cpr);

        // No extra CPR writes occurred across the entire lifecycle.
        assert!(
            write_rx.try_recv().is_err(),
            "unexpected duplicate CPR write on PTY"
        );

        let _ = service.close_session(&id).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unattached_real_pty_child_receives_cpr_without_native_surface() {
        let service = TerminalService::default();
        let root = tempfile::tempdir().unwrap();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args([
            "-c",
            "stty raw -echo 2>/dev/null; printf '\\033[6n'; dd bs=1 count=6 2>/dev/null | od -An -tx1; exit 0",
        ]);
        let context = super::super::pty::ResolvedSpawnContext {
            root: root.path().to_owned(),
            cwd: root.path().to_owned(),
            managed_workspace_id: None,
        };
        let (id, mut output_pump) = service
            .spawn_resolved_with_id(uuid::Uuid::new_v4().to_string(), command, 80, 24, context)
            .expect("spawn DSR child");

        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), output_pump.changed())
            .await
            .expect("child received CPR and exited without any native surface attached");

        let (snapshot, _stream) = service
            .attach(&id)
            .expect("first attach sees completed child output");
        let text = String::from_utf8_lossy(&snapshot);
        assert!(
            text.contains("1b") && text.contains("5b") && text.contains("52"),
            "child did not receive ESC[...R CPR reply: {text:?}"
        );
    }
}
