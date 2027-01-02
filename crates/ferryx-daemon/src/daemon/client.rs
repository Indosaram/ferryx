//! The backend's side of the daemon client: starting, waiting for and upgrading the daemon it may
//! own. The transport, requests and responses live in `ferryx-daemon-client`.
// allow: SIZE_OK — Daemon client UDS connection management, retries, and streaming channels
use crate::daemon::owner_admission;
use crate::daemon::protocol::DaemonResponse;
pub use ferryx_daemon_client::daemon::client::*;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};

const DAEMON_READY_TOKEN: &str = "FERRYX_DAEMON_READY";

// The first launch of a freshly installed bundle pays Gatekeeper/XProtect signature
// validation before the daemon can emit its readiness token, which regularly exceeds a
// few seconds on a cold cache. A daemon that genuinely fails to start closes stdout and is
// reported immediately by wait_for_daemon_ready, so this budget only bounds a live but slow
// start; it never delays a real failure.
pub const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(30);

fn admission_error(error: owner_admission::AdmissionError) -> IpcError {
    match error {
        owner_admission::AdmissionError::Busy(message) => {
            IpcError::new(IpcErrorCode::DaemonBusy, message)
        }
        owner_admission::AdmissionError::Io(message) => {
            IpcError::new(IpcErrorCode::InternalError, message)
        }
    }
}

/// QA receipt (`<barrier>/daemon-client-busy.receipt.jsonl`) written by the client when it
/// reports DAEMON_BUSY, so a runner observes the typed outcome instead of log prose.
#[cfg(feature = "local-split-qa")]
pub const DAEMON_CLIENT_BUSY_RECEIPT: &str = "daemon-client-busy";

/// Classifies the owner after an accepted connection answered no handshake frame in time. An
/// Alive or Unknown owner is busy, never replaced; only an Absent owner keeps the I/O error.
async fn classify_silent_handshake(socket_path: &Path) -> IpcError {
    let paths = owner_admission::AdmissionPaths::for_endpoint(socket_path);
    let state = ferryx_foundation::blocking::run_blocking(move || {
        Ok(owner_admission::classify_owner(
            &owner_admission::RuntimeProbe { paths: &paths },
        ))
    })
    .await;
    match state {
        Ok(owner_admission::OwnerState::Absent) => {
            IpcError::new(IpcErrorCode::IoError, "Handshake timed out")
        }
        Ok(state) => daemon_busy(
            format!("A daemon owner exists but did not answer the handshake in time ({state:?})"),
            "handshakeSilent",
            &state,
        ),
        Err(error) => error,
    }
}

/// The one DAEMON_BUSY shape for a live or unidentifiable owner that did not answer.
pub fn daemon_busy(message: String, cause: &str, state: &owner_admission::OwnerState) -> IpcError {
    tracing::warn!(code = "DAEMON_BUSY", cause, ?state, "{message}");
    IpcError::new(IpcErrorCode::DaemonBusy, message).with_details(json!({
        "type": "daemonOwnerBusy",
        "cause": cause,
        "ownerState": format!("{state:?}"),
    }))
}

/// The receipt line for one DAEMON_BUSY outcome: the code the caller receives and its details.
#[cfg(feature = "local-split-qa")]
fn daemon_busy_settlement(error: &IpcError) -> serde_json::Value {
    json!({
        "name": DAEMON_CLIENT_BUSY_RECEIPT,
        "code": error.code.to_string(),
        "details": error.details,
    })
}

/// Appends the receipt through `channel`, correlated to the armed listener stall when there is one.
#[cfg(feature = "local-split-qa")]
pub fn record_daemon_busy(
    channel: &ferryx_foundation::qa_barrier::QaBarrierChannel,
    error: &IpcError,
) {
    let operation_id =
        ferryx_foundation::qa_barrier::pending_listener_stall(channel.dir(), channel.run_id())
            .map(|spec| spec.operation_id)
            .or_else(|| channel.operation_id())
            .unwrap_or_default();
    channel.append_receipt(
        DAEMON_CLIENT_BUSY_RECEIPT,
        &operation_id,
        daemon_busy_settlement(error),
    );
}

/// QA builds: records a DAEMON_BUSY outcome for the runner; every other error and build is a no-op.
async fn report_daemon_busy(error: &IpcError) {
    #[cfg(feature = "local-split-qa")]
    if error.code == IpcErrorCode::DaemonBusy {
        let error = error.clone();
        let _ = ferryx_foundation::blocking::run_blocking(move || {
            match ferryx_foundation::qa_barrier::active_channel() {
                Some(channel) => record_daemon_busy(&channel, &error),
                None => {
                    if let Ok(channel) = ferryx_foundation::qa_barrier::QaBarrierChannel::from_env()
                    {
                        record_daemon_busy(&channel, &error);
                    }
                }
            }
            Ok(())
        })
        .await;
    }
    #[cfg(not(feature = "local-split-qa"))]
    let _ = error;
}

pub async fn wait_for_daemon_ready<R>(reader: R, timeout: Duration) -> Result<(), IpcError>
where
    R: AsyncBufRead + Unpin,
{
    let mut lines = reader.lines();
    tokio::time::timeout(timeout, async {
        while let Some(line) = lines.next_line().await.map_err(|error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to read daemon readiness output: {error}"),
            )
        })? {
            if line.trim() == DAEMON_READY_TOKEN {
                return Ok(());
            }
        }
        Err(IpcError::new(
            IpcErrorCode::InternalError,
            "Daemon process stdout closed before emitting readiness signal",
        ))
    })
    .await
    .map_err(|_| {
        IpcError::new(
            IpcErrorCode::InternalError,
            "Ferryx daemon startup timed out waiting for readiness signal",
        )
    })?
}

/// The first daemon version that keeps the sessions it exports alive during a handover.
///
/// Every earlier v5 daemon stopped each exported session's reader in a way its own lifecycle
/// watcher read as "the session ended", then closed those sessions (SIGTERM, then SIGKILL) while
/// the successor was still adopting them. Such a daemon cannot be handed over without losing
/// terminals, so it is replaced only once it has none.
const FIRST_SESSION_PRESERVING_HANDOVER_VERSION: &str = "2026.927.1";

/// Whether replacing a daemon that serves `live_sessions` sessions would lose some of them.
///
/// An idle daemon is always safe to replace. A busy one is safe only when its version provably
/// includes the session-preserving handover; an unknown or unparseable version cannot prove it.
///
/// A version alone is not proof. The 2026.1205.1 handover on 2026-12-06 replaced a
/// `2026.1204.2` daemon that passed this version check and still lost all 14 sessions it served,
/// because no keeper held those PTY masters: `daemon-crash.log` records `no keeper socket at
/// /tmp/ferryx-501/keeper.sock` at that daemon's own start. The successor could not adopt what
/// the predecessor had no keeper to export, so `keeper_live` is required here as well.
pub fn handover_would_lose_sessions(
    daemon_version: Option<&str>,
    live_sessions: usize,
    keeper_live: bool,
) -> bool {
    if live_sessions == 0 {
        return false;
    }
    // Sessions a keeper holds survive a handover whatever the daemon's version says; sessions held
    // only by this daemon die with it, because only the keeper owns the PTY masters across the
    // process boundary.
    if !keeper_live {
        return true;
    }
    !matches!(
        daemon_version
            .and_then(|version| compare_calver(version, FIRST_SESSION_PRESERVING_HANDOVER_VERSION)),
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
    )
}

/// How a GUI of this plan may ask a running daemon to upgrade (todo 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeRoute {
    /// No control-v1 endpoint: a pre-plan daemon. It is never sent UpgradeBinary or any control
    /// op; it stays the Alive owner until it exits on its own (todo 14).
    LegacyDaemon,
    /// The daemon serves control-v1 but does not list RequestUpgrade and handover-v1 (e.g.
    /// Windows): nothing is requested.
    Unsupported,
    /// The daemon lists RequestUpgrade and handover-v1: stage this build and send RequestUpgrade.
    RequestUpgrade,
}

/// Pure route decision from the daemon's control Hello (None: no control endpoint).
pub fn upgrade_route(hello: Option<&crate::daemon::control::HelloReply>) -> UpgradeRoute {
    use crate::daemon::control::{HANDOVER_V1_OP, OP_REQUEST_UPGRADE};
    let Some(hello) = hello else {
        return UpgradeRoute::LegacyDaemon;
    };
    let lists = |op: &str| hello.ops.iter().any(|listed| listed == op);
    if lists(OP_REQUEST_UPGRADE) && lists(HANDOVER_V1_OP) {
        UpgradeRoute::RequestUpgrade
    } else {
        UpgradeRoute::Unsupported
    }
}

/// Listener notified whenever [`set_deferred_upgrade_banner`] changes the active banner.
type DeferredUpgradeListener = std::sync::Arc<dyn Fn(Option<String>) + Send + Sync>;

fn deferred_upgrade_listener_slot() -> &'static parking_lot::Mutex<Option<DeferredUpgradeListener>>
{
    static LISTENER: std::sync::OnceLock<parking_lot::Mutex<Option<DeferredUpgradeListener>>> =
        std::sync::OnceLock::new();
    LISTENER.get_or_init(|| parking_lot::Mutex::new(None))
}

/// Registers the process-wide listener called whenever the deferred-upgrade banner changes.
pub fn register_deferred_upgrade_listener(listener: DeferredUpgradeListener) {
    *deferred_upgrade_listener_slot().lock() = Some(listener);
}

/// User-facing notice while a background daemon upgrade is deferred because the running daemon
/// refused commit (`HANDOVER_BUSY` or `UPGRADE_REFUSED`). Cleared once the upgrade succeeds or
/// settles on a non-busy outcome.
fn deferred_upgrade_slot() -> &'static parking_lot::Mutex<Option<String>> {
    static NOTICE: std::sync::OnceLock<parking_lot::Mutex<Option<String>>> =
        std::sync::OnceLock::new();
    NOTICE.get_or_init(|| parking_lot::Mutex::new(None))
}

/// The active deferred-upgrade notice for this process, if an automatic handover upgrade is
/// waiting for the running daemon to finish busy work.
pub fn deferred_upgrade_banner() -> Option<String> {
    deferred_upgrade_slot().lock().clone()
}

pub(crate) fn set_deferred_upgrade_banner(message: Option<String>) {
    let changed = {
        let mut slot = deferred_upgrade_slot().lock();
        if *slot == message {
            false
        } else {
            *slot = message.clone();
            true
        }
    };
    if changed {
        let listener = deferred_upgrade_listener_slot().lock().clone();
        if let Some(listener) = listener {
            listener(message);
        }
    }
}

/// The notice shown while a handover upgrade is deferred because the running daemon is busy.
pub const DEFERRED_UPGRADE_BUSY_BANNER: &str =
    "Update waiting: active supervisor or terminal work is still finishing. Ferryx will complete the background service update automatically at the next quiet moment.";

/// How long a GUI waits before it asks again after an upgrade attempt that could not reach a
/// definitive answer.
const UPGRADE_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

/// a request it forwards to an older generation may legitimately run 15 s (proxy.rs handshake
/// 5 s + reply 10 s). The commit is only retried later, so the GUI's own startup burst and any
/// slow forwarded request have time to finish, and the predecessor is never held in Prepared.
pub const HANDOVER_BUSY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// How long an accepted RequestUpgrade is watched for its result: the request's 30 s expiry, plus
/// the candidate's abort and the decision record.
pub const HANDOVER_RESULT_WINDOW: Duration =
    Duration::from_millis(crate::daemon::handover_request::REQUEST_TTL_MS + 30_000);

/// How an upgrade attempt follows up an accepted RequestUpgrade.
#[derive(Debug, Clone, Copy)]
pub struct UpgradeRetryPolicy {
    /// Delays before each new RequestUpgrade after a HANDOVER_BUSY commit refusal.
    pub busy_retry_delays: &'static [Duration],
    /// How long an accepted RequestUpgrade is watched for its result.
    pub result_window: Duration,
}

impl UpgradeRetryPolicy {
    pub(crate) const PRODUCTION: Self = Self {
        busy_retry_delays: &HANDOVER_BUSY_RETRY_DELAYS,
        result_window: HANDOVER_RESULT_WINDOW,
    };
}

/// The running daemon an upgrade attempt replaces, as its handshake reported it, and this GUI's
/// own binary mtime.
#[derive(Debug, Clone, Default)]
pub struct StaleDaemon {
    pub version: Option<String>,
    pub mtime_ms: Option<u64>,
    pub own_mtime: Option<u64>,
}

/// What became of an accepted RequestUpgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoverResult {
    /// The control endpoint now answers as the requested generation.
    TookOver,
    /// The candidate gave up and recorded this structured code (`CandidateOutcome::code`).
    Aborted(String),
    /// Neither within the watch window (e.g. a candidate older than the outcome record).
    Unknown,
}

/// Delay before the next RequestUpgrade, or None to stop. Only the predecessor's busy commit
/// gate is retried, at most `delays.len()` times; any other result ends the attempt.
pub fn handover_retry_delay(
    result: &HandoverResult,
    retries_done: usize,
    delays: &[Duration],
) -> Option<Duration> {
    match result {
        HandoverResult::Aborted(code) if code == crate::daemon::handover::HANDOVER_BUSY => {
            delays.get(retries_done).copied()
        }
        _ => None,
    }
}

/// Upper bound on a single control-v1 `Hello` probe so a stalled socket during predecessor
/// shutdown cannot hang handover polling past its deadline.
const CONTROL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

const HANDOVER_POLL_INITIAL: Duration = Duration::from_millis(25);

const HANDOVER_POLL_MAX: Duration = Duration::from_millis(250);

/// Connects to `control-v1` in `runtime_dir` and sends `Hello`, bounded by `timeout`.
/// Any connect, protocol, or timeout error returns `None` so callers can keep polling.
async fn probe_control_hello(
    runtime_dir: &Path,
    timeout: Duration,
) -> Option<crate::daemon::control::HelloReply> {
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    if timeout.is_zero() {
        return None;
    }
    let reply = tokio::time::timeout(timeout, async {
        match control::connect(runtime_dir).await {
            Ok(ControlConnection::Connected(mut client)) => {
                client.call(&ControlRequest::Hello).await.ok()
            }
            _ => None,
        }
    })
    .await
    .ok()
    .flatten();
    match reply {
        Some(ControlReply::Hello(hello)) => Some(hello),
        _ => None,
    }
}

/// Whether the control endpoint in `runtime_dir` answers Hello as `generation_key`.
async fn control_reports_generation(runtime_dir: &Path, generation_key: &str) -> bool {
    probe_control_hello(runtime_dir, CONTROL_PROBE_TIMEOUT)
        .await
        .is_some_and(|hello| hello.generation_key.as_deref() == Some(generation_key))
}

/// Checks for a recorded handover abort code without per-poll heap allocations.
async fn take_handover_abort_code(
    runtime_dir: &std::sync::Arc<Path>,
    generation_key: &std::sync::Arc<str>,
    requested_at_unix_ms: u64,
) -> Result<Option<String>, IpcError> {
    let dir = std::sync::Arc::clone(runtime_dir);
    let key = std::sync::Arc::clone(generation_key);
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(
            crate::daemon::handover_request::take_outcome(&dir, &key, requested_at_unix_ms)
                .map(|outcome| outcome.code),
        )
    })
    .await
}

/// Watches an accepted handover until either the candidate records an abort outcome or the
/// control endpoint answers from a successor PID (`pid != previous_pid`) whose generation key
/// matches (or is unset). Unlike [`await_handover_result`], this also handles same-generation
/// restarts where `generation_key` is unchanged.
pub async fn await_handover_takeover(
    runtime_dir: &Path,
    generation_key: &str,
    previous_pid: u32,
    requested_at_unix_ms: u64,
    window: Duration,
) -> Result<u32, HandoverResult> {
    let deadline = tokio::time::Instant::now() + window;
    let shared_dir: std::sync::Arc<Path> = std::sync::Arc::from(runtime_dir);
    let shared_key: std::sync::Arc<str> = std::sync::Arc::from(generation_key);
    let mut poll_delay = HANDOVER_POLL_INITIAL;

    loop {
        match take_handover_abort_code(&shared_dir, &shared_key, requested_at_unix_ms).await {
            Ok(Some(code)) => return Err(HandoverResult::Aborted(code)),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not read the handover outcome"),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Some(hello) =
            probe_control_hello(runtime_dir, remaining.min(CONTROL_PROBE_TIMEOUT)).await
        {
            let generation_matches = hello
                .generation_key
                .as_deref()
                .is_none_or(|key| key == generation_key);
            if hello.pid != 0 && hello.pid != previous_pid && generation_matches {
                return Ok(hello.pid);
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(HandoverResult::Unknown);
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = (poll_delay * 2).min(HANDOVER_POLL_MAX);
    }
}

/// Watches an accepted RequestUpgrade until the candidate recorded an outcome or the control
/// endpoint answers as `generation_key`, polling with adaptive backoff for at most `window`.
pub(crate) async fn await_handover_result(
    runtime_dir: &Path,
    generation_key: &str,
    requested_at_unix_ms: u64,
    window: Duration,
) -> HandoverResult {
    let deadline = tokio::time::Instant::now() + window;
    let shared_dir: std::sync::Arc<Path> = std::sync::Arc::from(runtime_dir);
    let shared_key: std::sync::Arc<str> = std::sync::Arc::from(generation_key);
    let mut poll_delay = Duration::from_millis(50);

    loop {
        match take_handover_abort_code(&shared_dir, &shared_key, requested_at_unix_ms).await {
            Ok(Some(code)) => return HandoverResult::Aborted(code),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not read the handover outcome"),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Some(hello) =
            probe_control_hello(runtime_dir, remaining.min(CONTROL_PROBE_TIMEOUT)).await
        {
            if hello.generation_key.as_deref() == Some(generation_key) {
                return HandoverResult::TookOver;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return HandoverResult::Unknown;
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = (poll_delay * 2).min(Duration::from_millis(500));
    }
}

/// Result of [`request_upgrade_via_control`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlUpgradeOutcome {
    /// Pre-plan daemon: nothing was sent to it.
    LegacyDaemonLeftAlone,
    /// The daemon does not offer a handover upgrade; only Hello was sent.
    Unsupported,
    /// RequestUpgrade accepted: the successor generation job was started as a handover candidate.
    /// The commit is decided later between that candidate and this daemon.
    Accepted {
        /// The staged generation the candidate runs.
        generation_key: String,
        /// When RequestUpgrade was sent, to tell this attempt's candidate outcome from older ones.
        requested_at_unix_ms: u64,
    },
    /// RequestUpgrade answered with this failure code; the daemon keeps serving.
    Refused(String),
}

/// Sends an upgrade request only through the control channel in `runtime_dir` (todo 8): Hello
/// first, then, when the daemon lists RequestUpgrade and handover-v1, `stage` this build and send
/// RequestUpgrade { staged_executable, generation_key }. A daemon without a control endpoint gets
/// no frame at all, and the data protocol's UpgradeBinary is never used.
pub async fn request_upgrade_via_control<F, Fut>(
    runtime_dir: &Path,
    stage: F,
) -> Result<ControlUpgradeOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>>,
{
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    let mut client = match control::connect(runtime_dir).await {
        Ok(ControlConnection::Missing) => return Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
        Ok(ControlConnection::Connected(client)) => client,
        Err(error) => return Err(format!("control connect failed: {error}")),
    };
    let hello = match client.call(&ControlRequest::Hello).await {
        Ok(ControlReply::Hello(hello)) => hello,
        Ok(other) => return Err(format!("unexpected control Hello reply: {other:?}")),
        Err(error) => return Err(format!("control Hello failed: {error}")),
    };
    match upgrade_route(Some(&hello)) {
        UpgradeRoute::LegacyDaemon => return Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
        UpgradeRoute::Unsupported => return Ok(ControlUpgradeOutcome::Unsupported),
        UpgradeRoute::RequestUpgrade => {}
    }
    send_request_upgrade_on_client(&mut client, stage).await
}

async fn send_request_upgrade_on_client<F, Fut>(
    client: &mut crate::daemon::control::ControlClient,
    stage: F,
) -> Result<ControlUpgradeOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>>,
{
    use crate::daemon::control::{ControlReply, ControlRequest};
    let staged = stage().await?;
    let generation_key = staged.key;
    let request = ControlRequest::RequestUpgrade {
        staged_executable: staged.executable.to_string_lossy().into_owned(),
        generation_key: Some(generation_key.clone()),
    };
    let requested_at_unix_ms = crate::daemon::owner_admission::unix_now_ms();
    match client.call(&request).await {
        Ok(ControlReply::UpgradeAccepted) => Ok(ControlUpgradeOutcome::Accepted {
            generation_key,
            requested_at_unix_ms,
        }),
        Ok(ControlReply::Failed(failure)) => Ok(ControlUpgradeOutcome::Refused(failure.code)),
        Ok(other) => Err(format!("unexpected RequestUpgrade reply: {other:?}")),
        Err(error) => Err(format!("RequestUpgrade failed: {error}")),
    }
}

/// Stages this executable's daemon runtime (todo 3) for a RequestUpgrade.
pub async fn stage_own_runtime() -> Result<crate::daemon::runtime_stage::StagedRuntime, String> {
    let root = crate::daemon::runtime_fs::daemon_runtime_root()
        .ok_or_else(|| "Cannot determine the daemon runtime directory".to_string())?;
    let exe =
        std::env::current_exe().map_err(|e| format!("Failed to get current exe path: {e}"))?;
    #[cfg(unix)]
    let exe = crate::daemon::supervisor_linux::daemon_executable(
        std::env::var_os("APPIMAGE").as_deref(),
        &exe,
    );
    crate::daemon::runtime_stage::stage_runtime_blocking(root, exe)
        .await
        .map_err(|error| error.to_string())
}

/// Upgrading and replacing the daemon, for a client that may own it.
pub trait DaemonUpdateControl {
    /// The user confirmed "Restart terminals now" for confirm_live_sessions terminals.
    fn restart_previous_version_terminals(
        &self,
        confirm_live_sessions: u32,
    ) -> impl Future<Output = Result<crate::daemon::update_pending::RestartOutcome, IpcError>> + Send;
    /// Re-reads the pending state (after CountChanged) without sending RetireWhenIdle twice.
    fn update_pending_status(
        &self,
    ) -> impl Future<Output = crate::daemon::update_pending::UpdatePending> + Send;
    /// Asks the running daemon to hand over to this build's staged runtime generation.
    fn upgrade_binary(&self) -> impl Future<Output = Result<DaemonResponse, IpcError>> + Send;
}

/// Starting a daemon and upgrading a stale one: the parts of the client only the backend has.
// Implemented and called in this crate and its white-box suites only, never through a generic bound
// that would need `Send`.
#[allow(async_fn_in_trait)]
pub trait DaemonOwner {
    async fn connect_or_spawn(&self) -> Result<DaemonStream, IpcError>;
    async fn wait_for_owner_endpoint(
        &self,
        state: &owner_admission::OwnerState,
    ) -> Result<DaemonStream, IpcError>;
    async fn run_upgrade_attempt<F, Fut>(
        temp_client: DaemonClient,
        target_client: DaemonClient,
        control_dir: PathBuf,
        stale: StaleDaemon,
        stage: F,
        policy: UpgradeRetryPolicy,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<
            Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>,
        >;
    async fn enter_update_pending(&self, running_version: Option<String>) -> IpcError;
    fn maybe_trigger_upgrade_if_stale(
        &self,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    );
    fn admit_upgrade_attempt(&self) -> bool;
    fn release_upgrade_latch_after_transient_failure(&self);
}

/// The backend's lifecycle: owner admission, supervision, spawning and control-channel upgrades.
#[derive(Clone)]
pub struct ServerLifecycle;

/// The daemon client of this process.
pub type DaemonClient = ferryx_daemon_client::daemon::client::DaemonClient<ServerLifecycle>;

impl DaemonLifecycle for ServerLifecycle {
    async fn connect_or_spawn(client: &DaemonClient) -> Result<DaemonStream, IpcError> {
        client.connect_or_spawn().await
    }
    async fn classify_silent_handshake(socket_path: &Path) -> IpcError {
        classify_silent_handshake(socket_path).await
    }
    async fn report_daemon_busy(error: &IpcError) {
        report_daemon_busy(error).await
    }
    async fn enter_update_pending(
        client: &DaemonClient,
        running_version: Option<String>,
    ) -> IpcError {
        client.enter_update_pending(running_version).await
    }
    fn trigger_upgrade_if_stale(
        client: &DaemonClient,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    ) {
        client.maybe_trigger_upgrade_if_stale(daemon_version, daemon_mtime_ms)
    }
}

impl ferryx_daemon_client::daemon::client::DynDaemonLifecycle for ServerLifecycle {
    fn connect_or_spawn<'a>(
        &'a self,
        client: &'a ferryx_daemon_client::daemon::client::DaemonClient<
            ferryx_daemon_client::daemon::client::RegisteredLifecycle,
        >,
    ) -> ferryx_daemon_client::daemon::client::BoxLifecycleFuture<'a, Result<DaemonStream, IpcError>>
    {
        let client: DaemonClient = client.with_lifecycle();
        Box::pin(async move { client.connect_or_spawn().await })
    }
    fn classify_silent_handshake<'a>(
        &'a self,
        socket_path: &'a Path,
    ) -> ferryx_daemon_client::daemon::client::BoxLifecycleFuture<'a, IpcError> {
        Box::pin(classify_silent_handshake(socket_path))
    }
    fn report_daemon_busy<'a>(
        &'a self,
        error: &'a IpcError,
    ) -> ferryx_daemon_client::daemon::client::BoxLifecycleFuture<'a, ()> {
        Box::pin(report_daemon_busy(error))
    }
    fn enter_update_pending<'a>(
        &'a self,
        client: &'a ferryx_daemon_client::daemon::client::DaemonClient<
            ferryx_daemon_client::daemon::client::RegisteredLifecycle,
        >,
        running_version: Option<String>,
    ) -> ferryx_daemon_client::daemon::client::BoxLifecycleFuture<'a, IpcError> {
        let client: DaemonClient = client.with_lifecycle();
        Box::pin(async move { client.enter_update_pending(running_version).await })
    }
    fn trigger_upgrade_if_stale(
        &self,
        client: &ferryx_daemon_client::daemon::client::DaemonClient<
            ferryx_daemon_client::daemon::client::RegisteredLifecycle,
        >,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    ) {
        let client: DaemonClient = client.with_lifecycle();
        client.maybe_trigger_upgrade_if_stale(daemon_version, daemon_mtime_ms);
    }
}

/// Registers [`ServerLifecycle`] as the process-wide default lifecycle for higher crates using
/// `DaemonClient<RegisteredLifecycle>`.
pub fn ensure_server_lifecycle_registered() {
    ferryx_daemon_client::daemon::client::register_daemon_lifecycle(std::sync::Arc::new(
        ServerLifecycle,
    ));
}

impl DaemonOwner for DaemonClient {
    async fn connect_or_spawn(&self) -> Result<DaemonStream, IpcError> {
        // Fast path: if daemon is already running, connect immediately without sleep or spawn lock.
        if let Ok(stream) = self.try_connect_existing_socket().await {
            return Ok(stream);
        }
        if let Some(wait) = self.existing_only {
            return self.wait_for_existing_daemon(wait).await;
        }

        // Bounded retry loop only if the socket file already exists on disk (e.g. during rolling handover when old
        // daemon unlinks the socket and new daemon binds it). If no socket file exists, do not waste 200ms sleeping.
        if fs::symlink_metadata(&self.socket_path).is_ok() {
            for attempt in 0..5 {
                if let Ok(stream) = self.try_connect_existing_socket().await {
                    return Ok(stream);
                }
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }

        // Single-flight spawn lock: ensures only one task attempts to spawn the daemon process at a time.
        let _spawn_guard = self.spawn_lock.lock().await;

        // Re-check after acquiring the lock: a concurrent task may have just finished spawning the daemon.
        if let Ok(stream) = self.try_connect_existing_socket().await {
            return Ok(stream);
        }

        // Owner admission (cross-process): classify the owner under admission.lock and start only
        // when it is Absent. An alive or unidentifiable owner is never reloaded or replaced; the
        // caller waits for its endpoint and otherwise reports DAEMON_BUSY.
        let paths = owner_admission::AdmissionPaths::for_endpoint(&self.socket_path);
        let admitted = {
            let paths = paths.clone();
            ferryx_foundation::blocking::run_blocking(move || {
                owner_admission::admit(
                    &paths,
                    &owner_admission::RuntimeProbe { paths: &paths },
                    &owner_admission::current_generation_key(),
                    owner_admission::ADMISSION_LOCK_DEADLINE,
                )
                .map_err(admission_error)
            })
            .await?
        };
        let _admission_guard = match admitted {
            owner_admission::Admit::Start(guard) => guard,
            owner_admission::Admit::Refuse(state) => {
                tracing::info!(
                    ?state,
                    "A daemon owner exists; waiting for its endpoint instead of starting one"
                );
                return self.wait_for_owner_endpoint(&state).await;
            }
        };

        // Launch external ferryx --daemon binary with exact bounded readiness event
        let binary_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ferryx"));

        // Prefer the supervised agent. It owns the daemon's lifetime, so quitting the GUI can no
        // longer take every terminal with it - the 2026-10-07 failure, where the daemon was a child
        // of the app and died with it leaving no record. The detached spawn below stays as the
        // fallback for platforms with no agent and for isolated runtimes, where installing one would
        // point the user's login autostart at a test build.
        // A user who turned autostart off still gets the start through the OS job (never as a GUI
        // child); the opt-out only keeps the job from launching at login. Nothing here ever
        // reloads a job: the owner was Absent under admission.
        // QA builds: FERRYX_QA_FORCE_FALLBACK=1 forces the detached fallback (todo 12 Q06).
        #[cfg(feature = "local-split-qa")]
        let supervised = crate::daemon::supervisor::supported()
            && !owner_admission::qa_probe_fault::force_fallback();
        #[cfg(not(feature = "local-split-qa"))]
        let supervised = crate::daemon::supervisor::supported();
        if supervised {
            let agent = ferryx_foundation::blocking::run_blocking(|| {
                crate::daemon::supervisor::ensure()
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))
            })
            .await;
            match agent {
                Ok(true) => {
                    tracing::info!("Daemon lifetime handed to the supervisor");
                    // A start was issued: wait for it, and never start a second daemon on top of
                    // a slow one. starting.json stays so other launchers see the pending start.
                    return self
                        .wait_for_supervised_daemon(DAEMON_READY_TIMEOUT)
                        .await
                        .map_err(|error| {
                            IpcError::new(
                                IpcErrorCode::DaemonBusy,
                                format!(
                                    "The supervised daemon did not publish its endpoint: {}",
                                    error.message
                                ),
                            )
                        });
                }
                // The job was already loaded and unchanged, so nothing was started (launchd ran it
                // once and the process is gone). Fall through to the detached spawn below instead
                // of reloading the job.
                Ok(false) => tracing::warn!(
                    "The supervisor started nothing; spawning a detached daemon instead"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    "Could not hand the daemon lifetime to the supervisor; spawning a detached daemon instead"
                ),
            }
            // No start was issued, so this caller's pending-start marker is withdrawn and the
            // owner is classified again, immediately before the fallback spawn.
            let paths = paths.clone();
            let state = ferryx_foundation::blocking::run_blocking(move || {
                owner_admission::withdraw_pending_start(&paths)
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
                let state = owner_admission::classify_owner(&owner_admission::RuntimeProbe {
                    paths: &paths,
                });
                if state == owner_admission::OwnerState::Absent {
                    owner_admission::record_pending_start(
                        &paths,
                        &owner_admission::current_generation_key(),
                        owner_admission::unix_now_ms(),
                    )
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
                }
                Ok(state)
            })
            .await?;
            if state != owner_admission::OwnerState::Absent {
                return self.wait_for_owner_endpoint(&state).await;
            }
        }

        // A detached daemon must outlive the GUI. Inside a job that forbids breakaway it would
        // stay in the GUI's job and die with it, so refuse instead of spawning it — except for
        // Microsoft Store / MSIX packages, where Windows always enforces a non-breakaway package
        // job and disables Task Scheduler registration, so running an app-scoped in-job daemon is
        // the only viable lifetime model.
        #[cfg(windows)]
        if crate::util::detach_keeps_child_in_job(crate::util::windows_detach_flags()) {
            if crate::daemon::supervisor::backend::windows_store_managed_externally() {
                tracing::info!(
                    "MSIX package job forbids breakaway; starting app-scoped in-job daemon (sessions end when app closes)"
                );
            } else {
                let paths = paths.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    owner_admission::withdraw_pending_start(&paths)
                        .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))
                })
                .await?;
                tracing::warn!(
                    code = "DAEMON_DETACH_UNAVAILABLE",
                    "Detach guard: the launcher's job forbids breakaway; no daemon was started"
                );
                return Err(IpcError::new(
                    IpcErrorCode::DaemonDetachUnavailable,
                    "Ferryx runs inside a job object that forbids breakaway; a daemon started from \
                     here would end with the app, so none was started",
                ));
            }
        }

        let mut command = tokio::process::Command::new(&binary_path);
        command
            .arg("--daemon")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // The detach must be configured on the std command: a child cannot change its session after
        // `exec`, so `pre_exec` is the only place this can happen.
        crate::util::detach_launched_child(command.as_std_mut());
        let mut child = command.spawn().map_err(|e| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!(
                    "Failed to spawn Ferryx daemon process ({}): {e}",
                    binary_path.display()
                ),
            )
        })?;
        // The readiness-timeout kills below may only ever target this just-spawned child.
        let spawned_pid = child.id();

        let stdout = child.stdout.take().ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InternalError,
                "Failed to capture daemon process stdout",
            )
        })?;

        if let Err(error) =
            wait_for_daemon_ready(BufReader::new(stdout), DAEMON_READY_TIMEOUT).await
        {
            debug_assert_eq!(
                child.id(),
                spawned_pid,
                "kill must target the spawned child"
            );
            let _ = child.kill().await;
            return Err(error);
        }

        if let Err(error) = Self::validate_existing_socket_path(&self.socket_path) {
            debug_assert_eq!(
                child.id(),
                spawned_pid,
                "kill must target the spawned child"
            );
            let _ = child.kill().await;
            return Err(error);
        }

        // Exactly one connection attempt after the readiness event; never poll and never fall back.
        Self::connect_socket(&self.socket_path).await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!("Failed to connect to daemon socket after readiness signal: {e}"),
            )
        })
    }

    /// An Alive or Unknown owner is never replaced: wait for its endpoint up to the readiness
    /// budget, then report DAEMON_BUSY. Nothing is started, reloaded, or killed.
    async fn wait_for_owner_endpoint(
        &self,
        state: &owner_admission::OwnerState,
    ) -> Result<DaemonStream, IpcError> {
        self.wait_for_supervised_daemon(DAEMON_READY_TIMEOUT)
            .await
            .map_err(|_| {
                daemon_busy(
                    format!("A daemon owner exists but did not answer in time ({state:?})"),
                    "endpointUnavailable",
                    state,
                )
            })
    }

    /// One upgrade attempt against the running daemon, after the latch was taken.
    async fn run_upgrade_attempt<F, Fut>(
        temp_client: DaemonClient,
        target_client: DaemonClient,
        control_dir: PathBuf,
        stale: StaleDaemon,
        stage: F,
        policy: UpgradeRetryPolicy,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<
            Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>,
        >,
    {
        let StaleDaemon {
            version: daemon_version,
            mtime_ms: daemon_mtime_ms,
            own_mtime,
        } = stale;
        let own_version = env!("FERRYX_APP_VERSION");
        // Handing a busy daemon of a lossy version over to this binary would kill the
        // terminals it serves, so that daemon keeps running until it is idle. The flag stays
        // set for that definitive answer, so this GUI checks once per run instead of on every
        // reconnect; a transient failure releases it after a cooldown.
        // A keeper is what makes an exported session outlive the daemon that serves it. Without a
        // live keeper the sessions this daemon holds die with it, so a handover with live sessions
        // is unsafe no matter which version is running.
        // A retry after a busy commit runs this whole check again: the daemon's sessions may
        // have changed during the delay.
        let mut busy_retries = 0;
        loop {
            // Probe control-v1 once and reuse the same connection for `RequestUpgrade`.
            // A single-daemon host advertising `RequestUpgrade` + `handover-v1` preserves live
            // PTYs directly via rolling `SCM_RIGHTS` handover without a separate PTY keeper.
            let control_outcome: Result<ControlUpgradeOutcome, String> = {
                use crate::daemon::control::{
                    self, ControlConnection, ControlReply, ControlRequest,
                };
                match control::connect(&control_dir).await {
                    Ok(ControlConnection::Connected(mut control_client)) => {
                        match control_client.call(&ControlRequest::Hello).await {
                            Ok(ControlReply::Hello(hello)) => match upgrade_route(Some(&hello)) {
                                UpgradeRoute::RequestUpgrade => {
                                    tracing::info!(
                                        "Daemon binary is stale (running daemon version: {daemon_version:?}, mtime: {daemon_mtime_ms:?}; own GUI version: {own_version}, mtime: {own_mtime:?}). Requesting a single-daemon handover upgrade through the control channel."
                                    );
                                    send_request_upgrade_on_client(&mut control_client, &stage)
                                        .await
                                }
                                UpgradeRoute::LegacyDaemon => {
                                    Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone)
                                }
                                UpgradeRoute::Unsupported => Ok(ControlUpgradeOutcome::Unsupported),
                            },
                            Ok(other) => Err(format!("unexpected control Hello reply: {other:?}")),
                            Err(error) => Err(format!("control Hello failed: {error}")),
                        }
                    }
                    Ok(ControlConnection::Missing) => {
                        let keeper_live = {
                            use crate::daemon::crash_supervisor::KeeperPresence as _;
                            crate::daemon::crash_supervisor::KeeperSocketProbe::for_runtime()
                                .live_keeper()
                                .is_live()
                        };
                        match temp_client.list_sessions().await {
                            Ok(sessions)
                                if handover_would_lose_sessions(
                                    daemon_version.as_deref(),
                                    sessions.len(),
                                    keeper_live,
                                ) =>
                            {
                                tracing::warn!(
                                    daemon_version = ?daemon_version,
                                    live_sessions = sessions.len(),
                                    keeper_live,
                                    "Deferring the daemon upgrade: replacing this legacy daemon would lose the sessions it serves"
                                );
                                return;
                            }
                            Ok(_) => Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Deferring the daemon upgrade: could not count the daemon's live sessions"
                                );
                                target_client.release_upgrade_latch_after_transient_failure();
                                return;
                            }
                        }
                    }
                    Err(error) => Err(format!("control connect failed: {error}")),
                }
            };
            match control_outcome {
                Ok(ControlUpgradeOutcome::Accepted {
                    generation_key,
                    requested_at_unix_ms,
                }) => {
                    tracing::info!(
                        "Daemon upgrade accepted: successor generation started as handover candidate. Invalidating cached connection."
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    target_client.invalidate_cached_connections().await;
                    // Accepted only means the candidate started; the commit is decided between it
                    // and the running daemon. A commit refused HANDOVER_BUSY leaves that daemon
                    // serving everything, so this GUI asks again later instead of staying on it
                    // for the rest of the run.
                    let result = await_handover_result(
                        &control_dir,
                        &generation_key,
                        requested_at_unix_ms,
                        policy.result_window,
                    )
                    .await;
                    if let Some(delay) =
                        handover_retry_delay(&result, busy_retries, policy.busy_retry_delays)
                    {
                        busy_retries += 1;
                        set_deferred_upgrade_banner(Some(DEFERRED_UPGRADE_BUSY_BANNER.to_string()));
                        tracing::warn!(
                            ?result,
                            retry = busy_retries,
                            delay_ms = delay.as_millis() as u64,
                            "Daemon upgrade commit was refused busy; asking again after a delay"
                        );
                        tokio::time::sleep(delay).await;
                        // A late commit or another GUI may have completed this handover during
                        // the delay; asking again would only hand over to the same generation.
                        if control_reports_generation(&control_dir, &generation_key).await {
                            set_deferred_upgrade_banner(None);
                            tracing::info!(
                                busy_retries,
                                "Requested daemon generation took over; no retry needed"
                            );
                            return;
                        }
                        continue;
                    }
                    tracing::info!(?result, busy_retries, "Daemon upgrade attempt settled");
                    // A daemon still busy after every retry is asked again after the cooldown, at
                    // a later handshake, so a supervisor that stays busy defers the upgrade
                    // instead of cancelling it for the rest of this run (sps-fix3-queue).
                    if matches!(&result, HandoverResult::Aborted(code) if code == crate::daemon::handover::HANDOVER_BUSY)
                    {
                        set_deferred_upgrade_banner(Some(DEFERRED_UPGRADE_BUSY_BANNER.to_string()));
                        target_client.release_upgrade_latch_after_transient_failure();
                    } else {
                        set_deferred_upgrade_banner(None);
                    }
                }
                Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone) => {
                    set_deferred_upgrade_banner(None);
                    tracing::info!(
                        "Running daemon predates the control channel; it is left running and is replaced only after it exits on its own."
                    );
                }
                Ok(ControlUpgradeOutcome::Unsupported) => {
                    set_deferred_upgrade_banner(None);
                    tracing::info!(
                        "Running daemon offers no handover upgrade on this platform. Suppressing further upgrade requests."
                    );
                }
                Ok(ControlUpgradeOutcome::Refused(code)) => {
                    tracing::info!(%code, "Daemon refused the upgrade request; it keeps serving every session.");
                    // UPGRADE_REFUSED means "not now" (an in-flight spawn holds the gate, a handover is
                    // already prepared, the successor job is busy): ask again after the cooldown.
                    if code == crate::daemon::control::CODE_UPGRADE_REFUSED {
                        set_deferred_upgrade_banner(Some(DEFERRED_UPGRADE_BUSY_BANNER.to_string()));
                        target_client.release_upgrade_latch_after_transient_failure();
                    } else {
                        set_deferred_upgrade_banner(None);
                    }
                }
                Err(e) => {
                    set_deferred_upgrade_banner(None);
                    tracing::warn!("Failed to send daemon upgrade request: {e}");
                    target_client.release_upgrade_latch_after_transient_failure();
                }
            }
            return;
        }
    }

    /// The owner speaks another data protocol (todo 9). Nothing is sent over the data protocol and
    /// nothing is shut down, terminated, retargeted or spawned. On Unix the GUI first asks for a
    /// session-preserving upgrade over the control channel (todo 8's RequestUpgrade); only when
    /// that is unsupported, refused, unavailable or fails, and always on Windows, it reads
    /// Inventory, asks the owner once to RetireWhenIdle, and reports DAEMON_UPDATE_PENDING.
    async fn enter_update_pending(&self, running_version: Option<String>) -> IpcError {
        let runtime_dir = self.control_runtime_dir();
        #[cfg(unix)]
        let upgrade = Some(request_upgrade_via_control(&runtime_dir, stage_own_runtime));
        #[cfg(not(unix))]
        let upgrade: Option<std::future::Ready<Result<ControlUpgradeOutcome, String>>> = None;
        // No cache invalidation here: the caller may hold a connection slot lock, and the mismatched
        // connection was never stored. The next request reconnects to whichever owner then answers.
        crate::daemon::update_pending::resolve_mismatch(&runtime_dir, running_version, upgrade)
            .await
            .into_error()
    }

    fn maybe_trigger_upgrade_if_stale(
        &self,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    ) {
        if cfg!(debug_assertions) {
            return;
        }
        let own_version = env!("FERRYX_APP_VERSION");
        let own_exe = std::env::current_exe().ok();
        let own_mtime = own_exe
            .as_ref()
            .and_then(|exe| ferryx_foundation::runtime_paths::get_file_mtime_ms(exe));

        if !should_request_upgrade(
            daemon_version.as_deref(),
            own_version,
            daemon_mtime_ms,
            own_mtime,
        ) {
            set_deferred_upgrade_banner(None);
            return;
        }

        if !self.admit_upgrade_attempt() {
            return;
        }

        let temp_client = self.upgrade_rpc_client();
        let target_client = self.clone();
        let control_dir = self.control_runtime_dir();

        ferryx_foundation::task::spawn(Self::run_upgrade_attempt(
            temp_client,
            target_client,
            control_dir,
            StaleDaemon {
                version: daemon_version,
                mtime_ms: daemon_mtime_ms,
                own_mtime,
            },
            stage_own_runtime,
            UpgradeRetryPolicy::PRODUCTION,
        ));
    }

    /// Takes the once-per-run upgrade latch.
    fn admit_upgrade_attempt(&self) -> bool {
        if self
            .upgrade_retry_after
            .lock()
            .is_some_and(|after| std::time::Instant::now() < after)
        {
            return false;
        }
        self.upgrade_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The attempt ended without a definitive answer (the daemon could not be asked): a later
    /// handshake may try again once the cooldown has passed.
    fn release_upgrade_latch_after_transient_failure(&self) {
        *self.upgrade_retry_after.lock() = Some(std::time::Instant::now() + UPGRADE_RETRY_COOLDOWN);
        self.upgrade_requested.store(false, Ordering::SeqCst);
    }
}

impl DaemonUpdateControl for DaemonClient {
    /// The user confirmed "Restart terminals now" for confirm_live_sessions terminals.
    async fn restart_previous_version_terminals(
        &self,
        confirm_live_sessions: u32,
    ) -> Result<crate::daemon::update_pending::RestartOutcome, IpcError> {
        let outcome = crate::daemon::update_pending::restart_terminals(
            &self.control_runtime_dir(),
            confirm_live_sessions,
        )
        .await
        .map_err(IpcError::internal)?;
        if matches!(
            outcome,
            crate::daemon::update_pending::RestartOutcome::Accepted { .. }
        ) {
            self.invalidate_cached_connections().await;
        }
        Ok(outcome)
    }

    /// Re-reads the pending state (after CountChanged) without sending RetireWhenIdle twice.
    async fn update_pending_status(&self) -> crate::daemon::update_pending::UpdatePending {
        crate::daemon::update_pending::enter(&self.control_runtime_dir(), None).await
    }

    /// Asks the running daemon to hand over to this build's staged runtime generation through the
    /// control channel (todo 8). A pre-plan daemon (no control endpoint) is left alone and
    /// answers UpgradeUnsupported; the protocol-5 UpgradeBinary request is never sent.
    async fn upgrade_binary(&self) -> Result<DaemonResponse, IpcError> {
        let outcome = request_upgrade_via_control(&self.control_runtime_dir(), stage_own_runtime)
            .await
            .map_err(IpcError::internal)?;
        Ok(match outcome {
            ControlUpgradeOutcome::Accepted { .. } => DaemonResponse::UpgradeScheduled,
            ControlUpgradeOutcome::LegacyDaemonLeftAlone
            | ControlUpgradeOutcome::Unsupported
            | ControlUpgradeOutcome::Refused(_) => DaemonResponse::UpgradeUnsupported,
        })
    }
}
