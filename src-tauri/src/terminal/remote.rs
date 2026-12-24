//! Same-target remote terminal runtime. SSH child ownership remains in `ssh::bridge`.
use super::output_hub::TerminalOutputHub;
use crate::scoped_contracts::TargetRef;
use crate::ssh::{bridge::*, helper_setup::HelperLocation, runtime::RemoteEnvironment, SshHost};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};

type Rpc<'a, T> = Pin<Box<dyn Future<Output = Result<T, BridgeError>> + Send + 'a>>;
pub type RemoteOperation = Pin<Box<dyn Future<Output = Result<(), RemoteFailure>> + Send>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionConfig {
    pub host: SshHost,
    pub environment: RemoteEnvironment,
    pub helper: HelperLocation,
    pub project_id: String,
    pub project_path: String,
    pub worktree: Option<String>,
    /// Opaque launcher identity; never interpreted as an agent resume command.
    pub agent_identity: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionDescriptor {
    pub backend_session_id: String,
    pub target: TargetRef,
    pub config: RemoteSessionConfig,
    pub client_request_id: String,
    pub remote_cursor: RemoteCursor,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteFailureKind {
    Transport,
    Authentication,
    Missing,
    Expired,
    Protocol,
    Busy,
    StaleGeneration,
    Disconnected,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct RemoteFailure {
    pub kind: RemoteFailureKind,
    pub message: String,
}
impl RemoteFailure {
    fn new(kind: RemoteFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub fn from_bridge(error: &BridgeError) -> Self {
        let text = error.to_string();
        let kind = match error {
            BridgeError::TargetNotFound => RemoteFailureKind::Missing,
            BridgeError::RemoteTargetExpired | BridgeError::TargetExpired { .. } => {
                RemoteFailureKind::Expired
            }
            BridgeError::ProcessExited { stderr, .. } => ssh_stderr_failure_kind(stderr),
            BridgeError::SshSetup(error) => {
                let details = error.details.as_ref();
                let stage = details
                    .and_then(|d| d.get("stage"))
                    .and_then(|v| v.as_str());
                if error.code == ferryx_foundation::ipc_error::IpcErrorCode::CliExecutableNotFound {
                    RemoteFailureKind::Missing
                } else if error.code != ferryx_foundation::ipc_error::IpcErrorCode::IoError {
                    RemoteFailureKind::Protocol
                } else if stage == Some("transport") {
                    RemoteFailureKind::Transport
                } else if stage == Some("execution")
                    && details
                        .and_then(|d| d.get("exitCode"))
                        .and_then(|v| v.as_i64())
                        == Some(255)
                {
                    details
                        .and_then(|d| d.get("stderr"))
                        .and_then(|v| v.as_str())
                        .map(ssh_stderr_failure_kind)
                        .unwrap_or(RemoteFailureKind::Protocol)
                } else {
                    RemoteFailureKind::Protocol
                }
            }
            BridgeError::Io(_) | BridgeError::ConnectionClosed | BridgeError::Timeout(_) => {
                RemoteFailureKind::Transport
            }
            BridgeError::SshPlan(_)
            | BridgeError::ProcessSpawn(_)
            | BridgeError::FrameTooLarge(_)
            | BridgeError::Protocol(_)
            | BridgeError::Remote(_)
            | BridgeError::HostMismatch { .. }
            | BridgeError::TargetMismatch { .. }
            | BridgeError::NotTransferable(_) => RemoteFailureKind::Protocol,
        };
        Self::new(kind, text)
    }
}
fn ssh_stderr_failure_kind(stderr: &str) -> RemoteFailureKind {
    let lower = stderr.to_lowercase();
    if lower.contains("permission denied")
        || lower.contains("authentication")
        || lower.contains("host key verification failed")
    {
        RemoteFailureKind::Authentication
    } else {
        RemoteFailureKind::Transport
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteConnectionState {
    Connected,
    Reconnecting,
    Disconnected,
    Expired,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteReplayGap {
    pub requested_after_cursor: RemoteCursor,
    pub available_from_cursor: RemoteCursor,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionDetails {
    pub descriptor: RemoteSessionDescriptor,
    pub state: RemoteConnectionState,
    pub generation: u64,
    pub attempts: u32,
    pub failure: Option<RemoteFailure>,
    pub replay_gap: Option<RemoteReplayGap>,
    pub pid: Option<RemotePid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteExportState {
    pub descriptor: RemoteSessionDescriptor,
    pub generation: u64,
    pub pending_size: Option<(u16, u16, u64)>,
    pub pid: Option<RemotePid>,
    pub bridge_transfer: Option<SshBridgeTransferState>,
}

pub(crate) trait AgentStateSink: Send + Sync {
    /// Synchronously accept an agent state update. Returns true if accepted (or already in that state).
    fn accept(&self, state: crate::daemon::agent_state::AgentState) -> bool;
    /// Release retained remote agent activity when the remote target exits or disconnects permanently.
    fn release(&self, _session_id: &str) {}
}

impl AgentStateSink for crate::daemon::agent_state::AgentStateHub {
    fn accept(&self, state: crate::daemon::agent_state::AgentState) -> bool {
        if let Some(current) = self.current(&state.session_id) {
            if current == state {
                return true;
            }
        }
        self.publish_canonical(state);
        true
    }

    fn release(&self, session_id: &str) {
        self.release_remote(session_id);
    }
}

/// Output polling class for a managed remote SSH session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDemand {
    /// At least one visible/active viewer consumes this session's terminal output.
    Active,
    /// No visible viewer is currently displaying this session; poll output at low frequency
    /// and low mux priority so background sessions cannot saturate narrow links (e.g. DERP).
    Background,
}

impl OutputDemand {
    fn stream_priority(self) -> crate::ssh::mux_client::StreamPriority {
        match self {
            Self::Active => crate::ssh::mux_client::StreamPriority::High,
            Self::Background => crate::ssh::mux_client::StreamPriority::Background,
        }
    }
}

/// Long-poll wait for an active (visible/focused) remote SSH session.
const ACTIVE_READ_WAIT_MS: u64 = 1000;
/// Non-blocking drain for background (hidden) remote SSH sessions so quiet sessions release
/// the shared background read slot in one RTT while busy sessions coalesce output across
/// [`BACKGROUND_READ_COALESCE_INTERVAL`].
const BACKGROUND_READ_WAIT_MS: u64 = 0;
/// Cadence between background `pty.read` polls while no visible viewer is attached.
pub(crate) const BACKGROUND_READ_COALESCE_INTERVAL: Duration = Duration::from_secs(2);
/// Maximum concurrent connect/read operations in flight across all background SSH sessions.
/// Active sessions bypass this gate completely.
const MAX_CONCURRENT_BACKGROUND_READS: usize = 2;

// Internal seam keeps deterministic tests at the actual controller boundary.
pub(crate) trait Transport: Send + Sync {
    fn describe<'a>(&'a self, target: &'a TargetRef) -> Rpc<'a, DescribeResult>;
    fn read<'a>(
        &'a self,
        target: &'a TargetRef,
        cursor: RemoteCursor,
        agent_after_revision: RemoteCursor,
    ) -> Rpc<'a, ReadResult>;
    fn read_with_wait<'a>(
        &'a self,
        target: &'a TargetRef,
        cursor: RemoteCursor,
        agent_after_revision: RemoteCursor,
        _wait_ms: u64,
    ) -> Rpc<'a, ReadResult> {
        self.read(target, cursor, agent_after_revision)
    }
    fn set_priority(&self, _priority: crate::ssh::mux_client::StreamPriority) {}
    fn write<'a>(&'a self, target: &'a TargetRef, bytes: &'a [u8]) -> Rpc<'a, ()>;
    fn resize<'a>(&'a self, target: &'a TargetRef, cols: u16, rows: u16) -> Rpc<'a, ()>;
    fn stop<'a>(&'a self, target: &'a TargetRef) -> Rpc<'a, ()>;
    fn as_ssh_bridge(&self) -> Option<&SshBridgeClient> {
        None
    }
    fn supports_agent_state(&self) -> bool {
        false
    }
}
impl Transport for SshBridgeClient {
    fn describe<'a>(&'a self, t: &'a TargetRef) -> Rpc<'a, DescribeResult> {
        Box::pin(self.reattach(t))
    }
    fn read<'a>(
        &'a self,
        t: &'a TargetRef,
        c: RemoteCursor,
        agent_after_revision: RemoteCursor,
    ) -> Rpc<'a, ReadResult> {
        self.read_with_wait(t, c, agent_after_revision, ACTIVE_READ_WAIT_MS)
    }
    fn read_with_wait<'a>(
        &'a self,
        t: &'a TargetRef,
        c: RemoteCursor,
        agent_after_revision: RemoteCursor,
        wait_ms: u64,
    ) -> Rpc<'a, ReadResult> {
        Box::pin(self.pty_read_with_agent_state(t, c, wait_ms, agent_after_revision))
    }
    fn set_priority(&self, priority: crate::ssh::mux_client::StreamPriority) {
        self.set_reader_priority(priority);
    }
    fn write<'a>(&'a self, t: &'a TargetRef, b: &'a [u8]) -> Rpc<'a, ()> {
        Box::pin(async move {
            if self.pty_write(t, b).await?.accepted {
                Ok(())
            } else {
                Err(BridgeError::Remote("Input rejected".into()))
            }
        })
    }
    fn resize<'a>(&'a self, t: &'a TargetRef, c: u16, r: u16) -> Rpc<'a, ()> {
        Box::pin(async move {
            self.pty_resize(t, c, r).await?;
            Ok(())
        })
    }
    fn stop<'a>(&'a self, t: &'a TargetRef) -> Rpc<'a, ()> {
        Box::pin(async move {
            self.pty_stop(t).await?;
            Ok(())
        })
    }
    fn as_ssh_bridge(&self) -> Option<&SshBridgeClient> {
        Some(self)
    }
    fn supports_agent_state(&self) -> bool {
        self.handshake_info()
            .capabilities
            .iter()
            .any(|c| c == "agentStateV1")
    }
}
pub(crate) trait Connector: Send + Sync {
    fn connect<'a>(&'a self, d: &'a RemoteSessionDescriptor) -> Rpc<'a, Arc<dyn Transport>>;
    fn delay(&self, attempt: u32) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}
struct SshConnector;
impl Connector for SshConnector {
    fn connect<'a>(&'a self, d: &'a RemoteSessionDescriptor) -> Rpc<'a, Arc<dyn Transport>> {
        Box::pin(async move {
            Ok(Arc::new(
                SshBridgeClient::connect_with_target(
                    &d.config.host,
                    &d.config.environment,
                    &d.config.helper,
                    Some(&d.target),
                )
                .await?,
            ) as Arc<dyn Transport>)
        })
    }
    fn delay(&self, attempt: u32) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(reconnect_backoff(attempt)))
    }
}
/// Delay before redial number `attempt + 1`: 250 ms doubling, capped at 32 s.
pub(crate) fn reconnect_backoff(attempt: u32) -> Duration {
    Duration::from_millis(250 * (1u64 << attempt.min(MAX_BACKOFF_SHIFT)))
}
pub(crate) struct Session {
    pub(crate) details: RemoteSessionDetails,
    transport: Option<Arc<dyn Transport>>,
    task: Option<tokio::task::JoinHandle<()>>,
    updates: watch::Sender<RemoteSessionDetails>,
    /// Same details as `updates`, but an output read that only advances `remote_cursor` stores
    /// the new value without waking receivers. Feeds the daemon's per-stream `RemoteStatus`
    /// frames, which must not be re-sent once per output chunk.
    status: watch::Sender<RemoteSessionDetails>,
    /// Latest client-requested size that never reached the remote PTY because the
    /// session was disconnected or the in-flight RPC failed. Re-applied on the next
    /// successful connect so pane geometry survives the connection race instead of
    /// leaving the remote PTY at its spawn defaults.
    pending_size: Option<(u16, u16, u64)>,
    pub(crate) agent_ack: RemoteCursor,
    /// Set by `close` while it stops the remote target; `retry` refuses to re-arm meanwhile.
    closing: bool,
}
const MAX_PENDING_OPERATIONS: usize = 17;
const MAX_PENDING_BYTES: usize = 256 * 1024;
pub(crate) const INPUT_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

struct QueuePermits {
    allocated_entries: usize,
    allocated_bytes: usize,
}

enum RemoteCommandKind {
    Write(Vec<u8>),
    Resize(u16, u16),
}

struct RemoteCommand {
    generation: u64,
    dispatch_deadline: tokio::time::Instant,
    kind: RemoteCommandKind,
    bytes: usize,
    reply: oneshot::Sender<Result<(), RemoteFailure>>,
}

pub(crate) struct Entry {
    pub(crate) state: Mutex<Session>,
    control: Arc<AsyncMutex<()>>,
    queue_tx: mpsc::UnboundedSender<RemoteCommand>,
    queue_permits: Arc<parking_lot::Mutex<QueuePermits>>,
    demand: watch::Sender<OutputDemand>,
}
impl Entry {
    fn notify(s: &Session) {
        s.updates.send_replace(s.details.clone());
        s.status.send_replace(s.details.clone());
    }
    /// Output-read publication. `updates` keeps exact per-read wakeups; `status` stores the exact
    /// details (cursor included) but only wakes when something other than `remote_cursor`
    /// changed, or when `force` marks a transition the details cannot show (replay gap, agent ack).
    fn notify_output(s: &Session, force: bool) {
        s.updates.send_replace(s.details.clone());
        publish_output_details(&s.status, &s.details, force);
    }
    #[cfg(all(test, unix))]
    pub(crate) fn notify_for_test(&self) {
        Self::notify(&self.state.lock());
    }
}
/// Stores `next` in the watch and returns whether receivers were woken. A cursor-only advance
/// updates the stored value silently, so `borrow()`/`details()` still see the exact cursor while
/// subscribers are not woken once per output chunk.
fn publish_output_details(
    updates: &watch::Sender<RemoteSessionDetails>,
    next: &RemoteSessionDetails,
    force: bool,
) -> bool {
    updates.send_if_modified(|current| {
        current.descriptor.remote_cursor = next.descriptor.remote_cursor;
        if !force && *current == *next {
            return false;
        }
        *current = next.clone();
        true
    })
}
pub struct RemoteRuntime {
    sessions: Mutex<HashMap<String, Arc<Entry>>>,
    settled: Mutex<SettledDetails>,
    released_local: Mutex<HashSet<String>>,
    hub: Arc<TerminalOutputHub>,
    connector: Arc<dyn Connector>,
    agent_sink: Arc<parking_lot::RwLock<Option<Arc<dyn AgentStateSink>>>>,
    background_read_slots: Arc<tokio::sync::Semaphore>,
    background_coalesce_interval: Duration,
    #[cfg(feature = "local-split-qa")]
    transport_qa_audit: Arc<parking_lot::Mutex<HashMap<String, Vec<TransportQaOwnerEvent>>>>,
}

#[cfg(feature = "local-split-qa")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransportQaOwnerEvent {
    pub sequence: u64,
    pub operation: String,
    pub outcome: String,
    pub backend_session_id: String,
    pub target: TargetRef,
    pub generation: Option<u64>,
}
/// Transport outages are retried with a bounded backoff (250 ms doubling up to
/// 2^MAX_BACKOFF_SHIFT, i.e. 32 s) until the host answers, the user closes the session, a
/// non-transport failure pauses recovery. Transport failures never prove process death, so
/// even a long outage retains the target and continues dialing at the capped interval.
const MAX_BACKOFF_SHIFT: u32 = 7;

/// Terminal observations are kept after the live entry is settled away. A pane keeps its
/// backend session id while it waits to resume, and the daemon must be able to answer what
/// happened to that id. Without this record the only evidence of the remote process exit
/// disappears with the entry, so the pane is told "unknown" forever instead of "expired".
const MAX_SETTLED_DETAILS: usize = 256;

#[derive(Default)]
struct SettledDetails {
    entries: HashMap<String, RemoteSessionDetails>,
    order: VecDeque<String>,
}

impl SettledDetails {
    fn record(&mut self, id: &str, details: RemoteSessionDetails) {
        if self.entries.insert(id.to_string(), details).is_none() {
            self.order.push_back(id.to_string());
        }
        while self.order.len() > MAX_SETTLED_DETAILS {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
    fn get(&self, id: &str) -> Option<RemoteSessionDetails> {
        self.entries.get(id).cloned()
    }
    fn forget(&mut self, id: &str) {
        if self.entries.remove(id).is_some() {
            self.order.retain(|candidate| candidate != id);
        }
    }
}

impl RemoteRuntime {
    pub fn new(hub: Arc<TerminalOutputHub>) -> Self {
        Self::with_connector(hub, Arc::new(SshConnector))
    }
    #[cfg(test)]
    pub(crate) fn with_sink(hub: Arc<TerminalOutputHub>, sink: Arc<dyn AgentStateSink>) -> Self {
        let r = Self::with_connector(hub, Arc::new(SshConnector));
        *r.agent_sink.write() = Some(sink);
        r
    }
    pub(crate) fn with_connector(
        hub: Arc<TerminalOutputHub>,
        connector: Arc<dyn Connector>,
    ) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            settled: Mutex::new(SettledDetails::default()),
            released_local: Mutex::new(HashSet::new()),
            hub,
            connector,
            agent_sink: Arc::new(parking_lot::RwLock::new(None)),
            background_read_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_BACKGROUND_READS,
            )),
            background_coalesce_interval: BACKGROUND_READ_COALESCE_INTERVAL,
            #[cfg(feature = "local-split-qa")]
            transport_qa_audit: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }
    #[cfg(test)]
    pub(crate) fn with_background_coalesce_interval(mut self, interval: Duration) -> Self {
        self.background_coalesce_interval = interval;
        self
    }
    #[cfg(test)]
    pub(crate) fn with_connector_and_sink(
        hub: Arc<TerminalOutputHub>,
        connector: Arc<dyn Connector>,
        sink: Arc<dyn AgentStateSink>,
    ) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            settled: Mutex::new(SettledDetails::default()),
            released_local: Mutex::new(HashSet::new()),
            hub,
            connector,
            agent_sink: Arc::new(parking_lot::RwLock::new(Some(sink))),
            background_read_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_BACKGROUND_READS,
            )),
            background_coalesce_interval: BACKGROUND_READ_COALESCE_INTERVAL,
            #[cfg(feature = "local-split-qa")]
            transport_qa_audit: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }
    pub(crate) fn set_agent_sink(&self, sink: Arc<dyn AgentStateSink>) {
        *self.agent_sink.write() = Some(sink);
    }
    /// Only this method invokes pty.spawn. Caller supplies an immutable, durable request ID.
    /// A product SSH pane opens on the target's daemon instead, so only the transport QA
    /// create reaches this.
    #[cfg(feature = "local-split-qa")]
    async fn create(
        &self,
        config: RemoteSessionConfig,
        mut params: SpawnParams,
        client_request_id: String,
    ) -> Result<RemoteSessionDescriptor, RemoteFailure> {
        if client_request_id.is_empty()
            || params
                .client_request_id
                .as_ref()
                .is_some_and(|id| id != &client_request_id)
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "A stable matching clientRequestId is required",
            ));
        }
        params.client_request_id = Some(client_request_id.clone());
        params.project_id = config.project_id.clone();
        params.worktree = config.worktree.clone();
        let cols = params.cols.unwrap_or(80);
        let rows = params.rows.unwrap_or(24);
        let client = SshBridgeClient::connect(&config.host, &config.environment, &config.helper)
            .await
            .map_err(|e| RemoteFailure::from_bridge(&e))?;
        let result = async {
            client
                .project_register(&config.project_id, &config.project_path)
                .await?;
            client.pty_spawn(&params).await
        }
        .await;
        // No reconnect path is allowed to call create, including uncertain spawn results.
        let spawned = result.map_err(|e| RemoteFailure::from_bridge(&e))?;
        client
            .validate_target(&spawned.target)
            .map_err(|e| RemoteFailure::from_bridge(&e))?;
        let d = RemoteSessionDescriptor {
            backend_session_id: uuid::Uuid::new_v4().to_string(),
            target: spawned.target,
            config,
            client_request_id,
            remote_cursor: RemoteCursor(0),
            cols,
            rows,
        };
        self.insert(d.clone(), Some(Arc::new(client)))?;
        Ok(d)
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn create_for_transport_qa(
        &self,
        config: RemoteSessionConfig,
        params: SpawnParams,
        client_request_id: String,
    ) -> Result<(RemoteSessionDescriptor, RemoteSessionDetails), RemoteFailure> {
        let descriptor = self.create(config, params, client_request_id).await?;
        self.record_transport_qa_event("create", "registered", &descriptor, None);
        let details = self
            .details(&descriptor.backend_session_id)
            .ok_or_else(|| {
                RemoteFailure::new(RemoteFailureKind::Missing, "Created QA session disappeared")
            })?;
        Ok((descriptor, details))
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) fn transport_qa_audit(&self, id: &str) -> Vec<TransportQaOwnerEvent> {
        self.transport_qa_audit
            .lock()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) fn transport_qa_subscribe(
        &self,
        id: &str,
    ) -> Result<watch::Receiver<RemoteSessionDetails>, RemoteFailure> {
        self.subscribe(id)
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn transport_qa_wait_state(
        &self,
        id: &str,
        state: RemoteConnectionState,
    ) -> Result<RemoteSessionDetails, RemoteFailure> {
        let mut updates = self.transport_qa_subscribe(id)?;
        loop {
            let current = updates.borrow().clone();
            if current.state == state {
                return Ok(current);
            }
            updates.changed().await.map_err(|_| {
                RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Remote state subscription closed",
                )
            })?;
        }
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn transport_qa_wait_refusals(
        &self,
        id: &str,
        count: u32,
    ) -> Result<RemoteSessionDetails, RemoteFailure> {
        let entry = self.entry(id)?;
        let mut updates = self.transport_qa_subscribe(id)?;
        let initial = entry.state.lock().details.clone();
        let descriptor = initial.descriptor;
        let initial_attempts = initial.attempts;
        if initial.state != RemoteConnectionState::Disconnected {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Busy,
                "Refusal count subscription must precede fault activation",
            ));
        }
        loop {
            let details = updates.borrow().clone();
            if details.state == RemoteConnectionState::Disconnected
                && details
                    .failure
                    .as_ref()
                    .is_some_and(|failure| failure.kind == RemoteFailureKind::Transport)
                && details.attempts.saturating_sub(initial_attempts) >= count
            {
                return Ok(details);
            }
            if details.state == RemoteConnectionState::Expired {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Owner left reconnecting state before refusal threshold",
                ));
            }
            if updates.changed().await.is_err() {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Remote state subscription closed",
                ));
            }
            let current = updates.borrow().clone();
            if current.descriptor.backend_session_id != descriptor.backend_session_id
                || current.descriptor.target != descriptor.target
            {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Protocol,
                    "Remote owner identity changed during refusal window",
                ));
            }
        }
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) fn transport_qa_release_fault_route(
        &self,
        id: &str,
    ) -> Result<RemoteSessionDetails, RemoteFailure> {
        let entry = self.entry(id)?;
        let details = entry.state.lock().details.clone();
        if details.state != RemoteConnectionState::Disconnected
            || details
                .failure
                .as_ref()
                .is_none_or(|failure| failure.kind != RemoteFailureKind::Transport)
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Busy,
                "Fault route can only be released after a transport disconnect",
            ));
        }
        self.record_transport_qa_event(
            "fault-route",
            "release-authorized",
            &details.descriptor,
            Some(details.generation),
        );
        Ok(details)
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn transport_qa_close(&self, id: &str) -> Result<(), RemoteFailure> {
        let descriptor = self.entry(id)?.state.lock().details.descriptor.clone();
        self.record_transport_qa_event("close", "requested", &descriptor, None);
        match self.close(id).await {
            Ok(()) => {
                self.record_transport_qa_event("close", "completed", &descriptor, None);
                Ok(())
            }
            Err(failure) => {
                self.record_transport_qa_event("close", "failed", &descriptor, None);
                Err(failure)
            }
        }
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn transport_qa_write(
        &self,
        id: &str,
        generation: u64,
        bytes: Vec<u8>,
    ) -> Result<(), RemoteFailure> {
        let descriptor = self.entry(id)?.state.lock().details.descriptor.clone();
        let operation = match self.write(id, generation, bytes) {
            Ok(operation) => operation,
            Err(failure) => {
                self.record_transport_qa_event(
                    "write",
                    "not-dispatched",
                    &descriptor,
                    Some(generation),
                );
                return Err(failure);
            }
        };
        self.record_transport_qa_event("write", "dispatched", &descriptor, Some(generation));
        match operation.await {
            Ok(()) => {
                self.record_transport_qa_event("write", "completed", &descriptor, Some(generation));
                Ok(())
            }
            Err(failure) => {
                self.record_transport_qa_event("write", "failed", &descriptor, Some(generation));
                Err(failure)
            }
        }
    }
    #[cfg(feature = "local-split-qa")]
    fn record_transport_qa_event(
        &self,
        operation: &str,
        outcome: &str,
        descriptor: &RemoteSessionDescriptor,
        generation: Option<u64>,
    ) {
        let mut audits = self.transport_qa_audit.lock();
        let events = audits
            .entry(descriptor.backend_session_id.clone())
            .or_default();
        events.push(TransportQaOwnerEvent {
            sequence: events.len() as u64 + 1,
            operation: operation.to_owned(),
            outcome: outcome.to_owned(),
            backend_session_id: descriptor.backend_session_id.clone(),
            target: descriptor.target.clone(),
            generation,
        });
    }
    #[cfg(feature = "local-split-qa")]
    pub(crate) fn transport_qa_recover(&self, id: &str) -> Result<(), RemoteFailure> {
        let entry = self.entry(id)?;
        let before = entry.state.lock().details.clone();
        self.record_transport_qa_event(
            "recovery",
            "requested",
            &before.descriptor,
            Some(before.generation),
        );
        self.retry(id)?;
        let after = self.details(id).ok_or_else(|| {
            RemoteFailure::new(RemoteFailureKind::Missing, "QA session details disappeared")
        })?;
        let outcome = if after.generation > before.generation {
            "rearmed"
        } else {
            "deduplicated"
        };
        self.record_transport_qa_event(
            "recovery",
            outcome,
            &after.descriptor,
            Some(after.generation),
        );
        Ok(())
    }
    /// Registers persisted identity and reattaches; never spawns a PTY.
    pub fn restore(&self, descriptor: RemoteSessionDescriptor) -> Result<(), RemoteFailure> {
        self.insert_with_demand(descriptor, None, OutputDemand::Active)
    }
    /// Registers a persisted session in [`OutputDemand::Background`] so startup recovery of
    /// hidden tabs does not saturate a shared SSH mux ahead of the active pane.
    pub fn restore_background(
        &self,
        descriptor: RemoteSessionDescriptor,
    ) -> Result<(), RemoteFailure> {
        self.insert_with_demand(descriptor, None, OutputDemand::Background)
    }
    /// Updates whether `id` has an active/visible output viewer. Promoting a background session
    /// wakes its reader immediately and raises its mux stream priority without reconnecting.
    pub fn set_output_demand(&self, id: &str, demand: OutputDemand) -> bool {
        let Ok(entry) = self.entry(id) else {
            return false;
        };
        let changed = entry.demand.send_if_modified(|current| {
            if *current == demand {
                false
            } else {
                *current = demand;
                true
            }
        });
        if let Some(transport) = entry.state.lock().transport.as_ref() {
            transport.set_priority(demand.stream_priority());
        }
        changed
    }
    pub fn output_demand(&self, id: &str) -> Option<OutputDemand> {
        self.entry(id).ok().map(|e| *e.demand.borrow())
    }
    #[cfg(any(test, feature = "local-split-qa"))]
    fn insert(
        &self,
        d: RemoteSessionDescriptor,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<(), RemoteFailure> {
        self.insert_with_demand(d, transport, OutputDemand::Active)
    }
    fn insert_with_demand(
        &self,
        d: RemoteSessionDescriptor,
        transport: Option<Arc<dyn Transport>>,
        initial_demand: OutputDemand,
    ) -> Result<(), RemoteFailure> {
        if d.target.host_id != d.config.host.id
            || d.backend_session_id.is_empty()
            || d.client_request_id.is_empty()
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Invalid persisted remote identity",
            ));
        }
        let mut map = self.sessions.lock();
        if map.contains_key(&d.backend_session_id) || self.hub.has_session(&d.backend_session_id) {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Backend session ID already registered",
            ));
        }
        if map
            .values()
            .any(|entry| entry.state.lock().details.descriptor.target == d.target)
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Remote target already has a session controller",
            ));
        }
        let id = d.backend_session_id.clone();
        self.hub.register_session(&id);
        self.hub.record_initial_size(&id, d.cols, d.rows);
        // The remote helper keeps no screen mirror, so this daemon answers OSC 7501 and
        // unattached VT queries for the session.
        self.hub.enable_program_status(&id);
        self.hub.enable_daemon_query_replies(&id);
        let details = RemoteSessionDetails {
            descriptor: d,
            state: RemoteConnectionState::Reconnecting,
            generation: 1,
            attempts: 0,
            failure: None,
            replay_gap: None,
            pid: None,
        };
        let (updates, _) = watch::channel(details.clone());
        let (status, _) = watch::channel(details.clone());
        let (demand, _) = watch::channel(initial_demand);
        let (queue_tx, queue_rx) = mpsc::unbounded_channel();
        let permits = Arc::new(parking_lot::Mutex::new(QueuePermits {
            allocated_entries: 0,
            allocated_bytes: 0,
        }));
        let entry = Arc::new(Entry {
            state: Mutex::new(Session {
                details,
                updates,
                status,
                transport: None,
                task: None,
                pending_size: None,
                agent_ack: RemoteCursor(0),
                closing: false,
            }),
            control: Arc::new(AsyncMutex::new(())),
            queue_tx,
            queue_permits: permits,
            demand,
        });
        tokio::spawn(queue_worker(
            queue_rx,
            Arc::downgrade(&entry),
            self.hub.clone(),
        ));
        self.released_local.lock().remove(&id);
        map.insert(id, entry.clone());
        self.launch(&entry, transport);
        Ok(())
    }
    fn entry(&self, id: &str) -> Result<Arc<Entry>, RemoteFailure> {
        self.sessions.lock().get(id).cloned().ok_or_else(|| {
            RemoteFailure::new(RemoteFailureKind::Missing, "Remote session not registered")
        })
    }
    pub fn contains(&self, id: &str) -> bool {
        self.sessions.lock().contains_key(id)
    }
    pub fn list(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }
    pub fn details(&self, id: &str) -> Option<RemoteSessionDetails> {
        self.entry(id).ok().map(|e| e.state.lock().details.clone())
    }
    /// Live details first, then the final observation of a session that has already been
    /// settled out of the runtime. Only terminal expiry is recorded; a session this daemon
    /// never owned (or one closed on purpose) stays absent.
    pub fn settled_details(&self, id: &str) -> Option<RemoteSessionDetails> {
        self.details(id).or_else(|| self.settled.lock().get(id))
    }
    /// Records a durable terminal observation restored from disk. A daemon restart must not
    /// turn a known exit back into "this daemon never heard of that id".
    pub(crate) fn record_settled(&self, id: &str, details: RemoteSessionDetails) {
        self.settled.lock().record(id, details);
    }
    /// Forgets a session whose target has ended (`Expired`: the remote process exited, its
    /// helper no longer owns it, or redials were exhausted). The entry leaves the runtime, so it
    /// is neither listed nor counted live, and its output hub entry is released. Nothing is sent
    /// to the remote host. Returns false when the session is not registered or not ended.
    pub fn settle_ended(&self, id: &str) -> bool {
        let entry = {
            let mut map = self.sessions.lock();
            let ended = map.get(id).is_some_and(|e| {
                let s = e.state.lock();
                s.details.state == RemoteConnectionState::Expired && !s.closing
            });
            if !ended {
                return false;
            }
            map.remove(id)
        };
        if let Some(entry) = entry {
            let mut state = entry.state.lock();
            // Publish the exit before dropping the entry: the pane still holds this id.
            self.settled.lock().record(id, state.details.clone());
            if let Some(task) = state.task.take() {
                task.abort();
            }
        }
        self.hub.remove_session(id);
        true
    }
    pub(crate) fn keeps_predecessor_alive(&self, id: &str) -> bool {
        self.entry(id).is_ok_and(|entry| {
            let state = entry.state.lock();
            match state.details.state {
                // A parked controller still owns a recoverable target. Only terminal
                // evidence (or removal by explicit close) permits predecessor retirement.
                RemoteConnectionState::Connected
                | RemoteConnectionState::Reconnecting
                | RemoteConnectionState::Disconnected => true,
                // Expiry is not completed settlement. The watcher retains the entry
                // until terminal publication, claim release and durable cleanup finish.
                RemoteConnectionState::Expired => true,
            }
        })
    }
    #[cfg(all(test, unix))]
    pub(crate) fn entry_for_test(&self, id: &str) -> Result<Arc<Entry>, RemoteFailure> {
        self.entry(id)
    }
    pub(crate) async fn settlement_gate(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, RemoteFailure> {
        Ok(self.entry(id)?.control.clone().lock_owned().await)
    }
    #[cfg(test)]
    pub(crate) fn take_recovery_owner_for_test(
        &self,
        id: &str,
    ) -> Result<tokio::task::JoinHandle<()>, RemoteFailure> {
        self.entry(id)?.state.lock().task.take().ok_or_else(|| {
            RemoteFailure::new(RemoteFailureKind::Missing, "Recovery owner not registered")
        })
    }
    #[cfg(test)]
    pub(crate) fn hold_dispatch_gate_for_test(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, RemoteFailure> {
        self.entry(id)?
            .control
            .clone()
            .try_lock_owned()
            .map_err(|_| {
                RemoteFailure::new(
                    RemoteFailureKind::Busy,
                    "test dispatch gate is already held",
                )
            })
    }
    pub fn subscribe(
        &self,
        id: &str,
    ) -> Result<watch::Receiver<RemoteSessionDetails>, RemoteFailure> {
        Ok(self.entry(id)?.state.lock().updates.subscribe())
    }
    /// Like [`Self::subscribe`], but not woken by output reads that only advance the cursor;
    /// `borrow()` still returns the exact current cursor.
    pub fn subscribe_status(
        &self,
        id: &str,
    ) -> Result<watch::Receiver<RemoteSessionDetails>, RemoteFailure> {
        Ok(self.entry(id)?.state.lock().status.subscribe())
    }
    /// Atomically captures the history snapshot from the hub while holding the remote session lock,
    /// guaranteeing the snapshot and remote generation cannot desync across reconnects.
    pub fn attach_snapshot_with_generation(
        &self,
        id: &str,
        after_sequence: Option<u64>,
    ) -> Result<(crate::terminal::output_hub::SessionAttachment, u64), RemoteFailure> {
        let e = self.entry(id)?;
        let s = e.state.lock();
        let generation = s.details.generation;
        let attachment = self
            .hub
            .subscribe_with_sequence(id, after_sequence)
            .ok_or_else(|| {
                RemoteFailure::new(RemoteFailureKind::Missing, "Session not found in hub")
            })?;
        Ok((attachment, generation))
    }

    /// Ranges variant of [`Self::attach_snapshot_with_generation`]: returns history segment
    /// byte offsets into the snapshot's flat history instead of materialized segment buffers.
    ///
    /// This is the replay a GUI consumes for a remote session, so it is cleaned before the
    /// offsets are taken: full replay-only device interrogation is stripped, while cursor
    /// requests still reach the terminal emulator. Only a full replay with an evicted head
    /// drops incomplete UTF-8; sequence resumes are byte-exact.
    /// Cleaning happens here rather than in the hub because the
    /// hub's snapshot is also the byte-exact source other callers account for by sequence.
    pub fn attach_snapshot_with_generation_ranges(
        &self,
        id: &str,
        after_sequence: Option<u64>,
    ) -> Result<
        (
            crate::terminal::output_hub::SessionAttachment,
            Vec<crate::terminal::output_hub::HistoryRange>,
            u64,
        ),
        RemoteFailure,
    > {
        let (attachment, ranges, generation, _ownership) =
            self.attach_snapshot_with_generation_ranges_for_owner(id, after_sequence, false)?;
        Ok((attachment, ranges, generation))
    }

    pub(crate) fn attach_snapshot_with_generation_ranges_for_owner(
        &self,
        id: &str,
        after_sequence: Option<u64>,
        claim_native_owner: bool,
    ) -> Result<
        (
            crate::terminal::output_hub::SessionAttachment,
            Vec<crate::terminal::output_hub::HistoryRange>,
            u64,
            crate::terminal::output_hub::AttachedQueryOwnership,
        ),
        RemoteFailure,
    > {
        let e = self.entry(id)?;
        let s = e.state.lock();
        let generation = s.details.generation;
        let (mut attachment, ranges, ownership) = self
            .hub
            .subscribe_with_sequence_ranges_for_owner(id, after_sequence, claim_native_owner)
            .ok_or_else(|| {
                RemoteFailure::new(RemoteFailureKind::Missing, "Session not found in hub")
            })?;
        let ranges = clean_replay(&mut attachment, ranges, after_sequence);
        Ok((attachment, ranges, generation, ownership))
    }
    fn launch(&self, entry: &Arc<Entry>, initial: Option<Arc<dyn Transport>>) {
        let mut state = entry.state.lock();
        let generation = state.details.generation;
        let e = entry.clone();
        let hub = self.hub.clone();
        let connector = self.connector.clone();
        let sink = Arc::clone(&self.agent_sink);
        let bg_slots = Arc::clone(&self.background_read_slots);
        let bg_interval = self.background_coalesce_interval;
        state.task = Some(tokio::spawn(async move {
            run(
                e,
                hub,
                connector,
                generation,
                initial,
                sink,
                bg_slots,
                bg_interval,
            )
            .await;
        }));
    }
    /// Explicit retry is deduplicated while reconnecting and only describes the stored target.
    /// A retry that arrives while `close` is stopping the target is refused: re-arming then would
    /// launch a reconnect loop for an entry that `close` is about to remove from the runtime,
    /// leaving an orphaned task dialing the host forever.
    pub fn retry(&self, id: &str) -> Result<(), RemoteFailure> {
        let e = self.entry(id)?;
        {
            let mut s = e.state.lock();
            if s.closing {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Remote terminal is closing",
                ));
            }
            // An expired target cannot be revived (reconnect only describes the stored target),
            // and the daemon's status watcher has already ended for it, so re-arming would leave
            // the pane parked in `reconnecting` with no further status events.
            if s.details.state == RemoteConnectionState::Expired {
                return Err(s.details.failure.clone().unwrap_or_else(|| {
                    RemoteFailure::new(
                        RemoteFailureKind::Expired,
                        "Remote session has expired; open a new terminal",
                    )
                }));
            }
            if matches!(
                s.details.state,
                RemoteConnectionState::Connected | RemoteConnectionState::Reconnecting
            ) {
                return Ok(());
            }
            if let Some(task) = s.task.take() {
                task.abort();
            }
            s.details.generation += 1;
            s.details.state = RemoteConnectionState::Reconnecting;
            s.details.attempts = 0;
            s.transport = None;
            Entry::notify(&s);
        }
        self.launch(&e, None);
        Ok(())
    }
    /// Admission is synchronous. No queued control lock; future rechecks generation at dispatch.
    pub fn write(
        &self,
        id: &str,
        generation: u64,
        bytes: Vec<u8>,
    ) -> Result<RemoteOperation, RemoteFailure> {
        self.operation(id, generation, Some(bytes), None)
    }
    pub fn resize(
        &self,
        id: &str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> Result<RemoteOperation, RemoteFailure> {
        self.operation(id, generation, None, Some((cols, rows)))
    }
    fn operation(
        &self,
        id: &str,
        generation: u64,
        bytes: Option<Vec<u8>>,
        size: Option<(u16, u16)>,
    ) -> Result<RemoteOperation, RemoteFailure> {
        let e = self.entry(id)?;
        // Interactive input/resize always needs immediate output feedback even if a visibility
        // update has not reached the daemon yet.
        self.set_output_demand(id, OutputDemand::Active);
        Self::enqueue(&e, generation, bytes, size)
    }
    /// Admits one write or resize on `e` for `generation`; the queue worker dispatches it.
    fn enqueue(
        e: &Entry,
        generation: u64,
        bytes: Option<Vec<u8>>,
        size: Option<(u16, u16)>,
    ) -> Result<RemoteOperation, RemoteFailure> {
        {
            let mut s = e.state.lock();
            if let Err(error) = check_connected(&s, generation) {
                if let Some((cols, rows)) = size {
                    // Only a same-generation outage may retain the desired geometry:
                    // a stale-generation op must never seed pending_size, otherwise
                    // its old geometry is replayed onto the next connection. The
                    // queue-worker dispatch path applies the same rule.
                    if error.kind == RemoteFailureKind::Disconnected {
                        let overwrite = s
                            .pending_size
                            .as_ref()
                            .is_none_or(|&(_, _, gen)| generation >= gen);
                        if overwrite {
                            s.pending_size = Some((cols, rows, generation));
                        }
                    }
                }
                return Err(error);
            }
        }

        let payload_bytes = bytes.as_ref().map(|b| b.len()).unwrap_or(32);
        let (reply_tx, reply_rx) = oneshot::channel();
        let kind = match (bytes, size) {
            (Some(b), _) => RemoteCommandKind::Write(b),
            (_, Some((c, r))) => RemoteCommandKind::Resize(c, r),
            _ => unreachable!(),
        };

        let cmd = RemoteCommand {
            generation,
            dispatch_deadline: tokio::time::Instant::now() + INPUT_QUEUE_TIMEOUT,
            kind,
            bytes: payload_bytes,
            reply: reply_tx,
        };

        {
            let mut permits = e.queue_permits.lock();
            if permits.allocated_entries >= MAX_PENDING_OPERATIONS
                || permits.allocated_bytes + payload_bytes > MAX_PENDING_BYTES
            {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Busy,
                    "Remote control queue is full",
                ));
            }
            if e.queue_tx.send(cmd).is_err() {
                return Err(RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Remote queue worker dropped",
                ));
            }
            permits.allocated_entries += 1;
            permits.allocated_bytes += payload_bytes;
        }

        Ok(Box::pin(async move {
            match reply_rx.await {
                Ok(res) => res,
                Err(_) => Err(RemoteFailure::new(
                    RemoteFailureKind::Disconnected,
                    "Remote terminal operation cancelled",
                )),
            }
        }))
    }
    /// User intent only. Outage close establishes a connection solely to stop the explicit target.
    pub async fn close(&self, id: &str) -> Result<(), RemoteFailure> {
        let e = match self.entry(id) {
            Ok(entry) => entry,
            Err(error) => {
                // Closing a pane is deliberate even when its target already ended, so an
                // already-settled id must not answer for itself afterwards.
                self.settled.lock().forget(id);
                return Err(error);
            }
        };
        let _gate = e.control.lock().await;
        let (d, client) = {
            let mut s = e.state.lock();
            if let Some(t) = s.task.take() {
                t.abort();
            }
            s.details.generation += 1;
            s.details.state = RemoteConnectionState::Disconnected;
            s.closing = true;
            let c = s.transport.take();
            Entry::notify(&s);
            (s.details.descriptor.clone(), c)
        };
        let result = async {
            let client = match client {
                Some(c) => c,
                None => self.connector.connect(&d).await?,
            };
            client.stop(&d.target).await
        }
        .await;
        if let Err(error) = result {
            let f = RemoteFailure::from_bridge(&error);
            // The target is already gone (its helper restarted with a new owner/epoch, or it no
            // longer knows the target): there is nothing left to stop, so the close succeeded.
            let target_gone = matches!(
                f.kind,
                RemoteFailureKind::Expired | RemoteFailureKind::Missing
            );
            {
                let mut s = e.state.lock();
                fail(&mut s, f.clone());
                if f.kind == RemoteFailureKind::Transport {
                    s.details.state = RemoteConnectionState::Disconnected;
                }
                Entry::notify(&s);
            }
            // The terminal was closed: whether its target is already gone or only unreachable,
            // forget it locally so it is neither listed nor restored (and redialed) after a
            // daemon restart. An unreachable target is still reported to the caller.
            self.released_local.lock().remove(id);
            self.sessions.lock().remove(id);
            self.settled.lock().forget(id);
            self.hub.remove_session(id);
            return if target_gone { Ok(()) } else { Err(f) };
        }
        self.released_local.lock().remove(id);
        self.sessions.lock().remove(id);
        self.settled.lock().forget(id);
        self.hub.remove_session(id);
        Ok(())
    }
    /// Exports the full session state for handover ownership transfer.
    /// Produces full RemoteSessionDescriptor, exact remote_cursor, exact generation,
    /// pending size, pid, and captured SSH bridge transfer state.
    pub async fn export_entry(&self, id: &str) -> Result<RemoteExportState, RemoteFailure> {
        let e = self.entry(id)?;
        let _gate = e.control.lock().await;

        let bridge_client = {
            let s = e.state.lock();
            s.transport
                .as_ref()
                .and_then(|t| t.as_ssh_bridge().cloned())
        };

        let bridge_transfer = if let Some(ref client) = bridge_client {
            client
                .pause_for_transfer()
                .await
                .map_err(|e| RemoteFailure::from_bridge(&e))?;
            let state = match client.export_transfer_state().await {
                Ok(s) => s,
                Err(e) => {
                    let _ = client.unpause_after_rollback().await;
                    return Err(RemoteFailure::from_bridge(&e));
                }
            };
            Some(state)
        } else {
            None
        };

        let (descriptor, generation, pending_size, pid) = {
            let mut s = e.state.lock();
            if let Some(task) = s.task.take() {
                task.abort();
            }
            (
                s.details.descriptor.clone(),
                s.details.generation,
                s.pending_size,
                s.details.pid,
            )
        };

        Ok(RemoteExportState {
            descriptor,
            generation,
            pending_size,
            pid,
            bridge_transfer,
        })
    }

    /// Alias for `export_entry`.
    pub async fn export_for_transfer(&self, id: &str) -> Result<RemoteExportState, RemoteFailure> {
        self.export_entry(id).await
    }

    /// Detaches the session's SSH bridge without killing the local SSH child process.
    pub async fn detach_without_kill(&self, id: &str) -> Result<(), RemoteFailure> {
        let e = self.entry(id)?;
        let _gate = e.control.lock().await;
        let bridge = {
            let mut s = e.state.lock();
            if let Some(t) = s.task.take() {
                t.abort();
            }
            s.transport.take().and_then(|t| t.as_ssh_bridge().cloned())
        };
        if let Some(bridge) = bridge {
            bridge.detach_without_kill().await;
        }
        Ok(())
    }

    /// Releases local ownership of an SSH session without stopping the remote PTY target.
    ///
    /// Used when a retiring predecessor daemon cooperatively hands a retained SSH session back
    /// to the successor: the local SSH bridge is closed cleanly (no orphan `ssh` process), the
    /// session is removed from this daemon's registry and output hub, and the remote PTY keeps
    /// running so the successor can immediately reattach via `restore()`.
    pub async fn release_local(&self, id: &str) -> Result<(), RemoteFailure> {
        let Ok(e) = self.entry(id) else {
            self.settled.lock().forget(id);
            return Ok(());
        };
        let _gate = e.control.lock().await;
        // Record the local-only release before waking the session watcher or removing the entry
        // so `watch_remote_session_with_baseline` never deletes the shared `remote_sessions.json`
        // descriptor that the successor daemon relies on.
        self.released_local.lock().insert(id.to_string());
        let transport = {
            let mut s = e.state.lock();
            if let Some(t) = s.task.take() {
                t.abort();
            }
            s.closing = true;
            s.transport.take()
        };
        drop(transport);
        self.sessions.lock().remove(id);
        self.settled.lock().forget(id);
        self.hub.remove_session(id);
        Entry::notify(&e.state.lock());
        Ok(())
    }

    /// Consumes the local-only release marker for `id` if `release_local` detached it.
    pub(crate) fn take_released_local(&self, id: &str) -> bool {
        self.released_local.lock().remove(id)
    }

    /// Live-imports a transferred session into this runtime.
    ///
    /// Distinct from `RemoteRuntime::restore`:
    /// - Preserves `RemoteCursor` and `generation` exactly (never reset to 0 or 1).
    /// - Never reconnects.
    /// - Never spawns a new remote PTY.
    /// - Attaches directly to the existing `TerminalOutputHub` session without failing.
    #[cfg(test)]
    pub(crate) fn live_import(
        &self,
        state: RemoteExportState,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<(), RemoteFailure> {
        let transport = match transport {
            Some(t) => Some(t),
            None => {
                if let Some(bts) = state.bridge_transfer.clone() {
                    let client = SshBridgeClient::from_transfer_state(bts)
                        .map_err(|e| RemoteFailure::from_bridge(&e))?;
                    Some(Arc::new(client) as Arc<dyn Transport>)
                } else {
                    None
                }
            }
        };
        self.insert_live(state, transport)
    }

    /// Alias for `live_import`.
    #[cfg(test)]
    pub(crate) fn import_transferred(
        &self,
        state: RemoteExportState,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<(), RemoteFailure> {
        self.live_import(state, transport)
    }

    #[cfg(test)]
    fn insert_live(
        &self,
        state: RemoteExportState,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<(), RemoteFailure> {
        let d = state.descriptor;
        if d.target.host_id != d.config.host.id
            || d.backend_session_id.is_empty()
            || d.client_request_id.is_empty()
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Invalid persisted remote identity",
            ));
        }
        let mut map = self.sessions.lock();
        if map.contains_key(&d.backend_session_id) {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Backend session ID already registered",
            ));
        }
        if map
            .values()
            .any(|entry| entry.state.lock().details.descriptor.target == d.target)
        {
            return Err(RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Remote target already has a session controller",
            ));
        }
        let id = d.backend_session_id.clone();
        if !self.hub.has_session(&id) {
            self.hub.register_session(&id);
            self.hub.record_initial_size(&id, d.cols, d.rows);
        }
        self.hub.enable_program_status(&id);
        self.hub.enable_daemon_query_replies(&id);
        let details = RemoteSessionDetails {
            descriptor: d,
            state: RemoteConnectionState::Connected,
            generation: state.generation,
            attempts: 0,
            failure: None,
            replay_gap: None,
            pid: state.pid,
        };
        let (updates, _) = watch::channel(details.clone());
        let (status, _) = watch::channel(details.clone());
        let (demand, _) = watch::channel(OutputDemand::Active);
        let (queue_tx, queue_rx) = mpsc::unbounded_channel();
        let permits = Arc::new(parking_lot::Mutex::new(QueuePermits {
            allocated_entries: 0,
            allocated_bytes: 0,
        }));
        let entry = Arc::new(Entry {
            state: Mutex::new(Session {
                details,
                updates,
                status,
                transport: transport.clone(),
                task: None,
                pending_size: state.pending_size,
                agent_ack: RemoteCursor(0),
                closing: false,
            }),
            control: Arc::new(AsyncMutex::new(())),
            queue_tx,
            queue_permits: permits,
            demand,
        });
        tokio::spawn(queue_worker(
            queue_rx,
            Arc::downgrade(&entry),
            self.hub.clone(),
        ));
        self.released_local.lock().remove(&id);
        map.insert(id, entry.clone());
        if let Some(client) = transport {
            self.launch_live(&entry, client);
        }
        Ok(())
    }

    #[cfg(test)]
    fn launch_live(&self, entry: &Arc<Entry>, client: Arc<dyn Transport>) {
        let mut state = entry.state.lock();
        let generation = state.details.generation;
        let e = entry.clone();
        let hub = self.hub.clone();
        let connector = self.connector.clone();
        let sink = Arc::clone(&self.agent_sink);
        let bg_slots = Arc::clone(&self.background_read_slots);
        let bg_interval = self.background_coalesce_interval;
        state.task = Some(tokio::spawn(async move {
            run_live(
                e,
                hub,
                connector,
                generation,
                client,
                sink,
                bg_slots,
                bg_interval,
            )
            .await;
        }));
    }
}
impl Drop for RemoteRuntime {
    fn drop(&mut self) {
        for e in self.sessions.get_mut().values() {
            let mut s = e.state.lock();
            if let Some(t) = s.task.take() {
                t.abort();
            }
            s.transport = None;
            s.details.generation += 1;
            s.details.state = RemoteConnectionState::Disconnected;
            Entry::notify(&s);
        }
    }
}
fn check_connected(s: &Session, generation: u64) -> Result<(), RemoteFailure> {
    if s.details.generation != generation {
        return Err(RemoteFailure::new(
            RemoteFailureKind::StaleGeneration,
            "Input belongs to an old connection generation",
        ));
    }
    if s.details.state != RemoteConnectionState::Connected {
        return Err(RemoteFailure::new(
            RemoteFailureKind::Disconnected,
            "Remote terminal is not connected; input was not sent",
        ));
    }
    Ok(())
}
/// Writes OSC 7501 support query replies to the remote target through the entry's input queue
/// at `generation`, in a spawned task: the read loop never waits for the write. Call without the
/// entry's state lock held.
fn spawn_program_status_replies(e: &Entry, generation: u64, replies: Vec<Vec<u8>>) {
    for reply in replies {
        match RemoteRuntime::enqueue(e, generation, Some(reply), None) {
            Ok(pending) => {
                tokio::spawn(async move {
                    if let Err(error) = pending.await {
                        tracing::debug!(%error, "program status query reply not written");
                    }
                });
            }
            Err(error) => {
                tracing::debug!(%error, "program status query reply not admitted");
                return;
            }
        }
    }
}

fn fail(s: &mut Session, failure: RemoteFailure) {
    if s.details.state == RemoteConnectionState::Expired {
        return;
    }
    s.transport = None;
    s.details.state = match failure.kind {
        RemoteFailureKind::Expired => RemoteConnectionState::Expired,
        RemoteFailureKind::Transport => RemoteConnectionState::Reconnecting,
        _ => RemoteConnectionState::Disconnected,
    };
    s.details.failure = Some(failure);
    Entry::notify(s);
}

fn process_agent_snapshot(
    snapshot: &AgentStateSnapshot,
    supports_agent_state: bool,
    backend_session_id: &str,
    current_ack: RemoteCursor,
    sink: Option<&Arc<dyn AgentStateSink>>,
) -> Option<RemoteCursor> {
    if !supports_agent_state {
        tracing::warn!(
            session_id = backend_session_id,
            "Ignoring unexpected agentState in read response: agentStateV1 capability was not negotiated"
        );
        return None;
    }
    if ferryx_core::protocol_kernels::AgentStateWord::admit(&snapshot.state).is_none() {
        tracing::debug!(
            session_id = backend_session_id,
            state = %snapshot.state,
            "Rejecting agent state with invalid state string"
        );
        return None;
    }
    if snapshot.revision.0 == 0 || snapshot.revision <= current_ack {
        return None;
    }
    let provider_session = snapshot
        .provider_session
        .as_ref()
        .and_then(|val| {
            serde_json::from_value::<crate::daemon::protocol::AgentProviderSession>(val.clone())
                .ok()
        })
        .filter(|provider| {
            snapshot.agent.as_deref().is_some_and(|agent| {
                crate::terminal::shell::resolve_agent_resume_plan(agent, provider).is_ok()
            })
        });
    let candidate = crate::daemon::agent_state::AgentState {
        session_id: backend_session_id.to_string(),
        state: snapshot.state.clone(),
        agent: snapshot.agent.clone(),
        provider_session,
        detail: snapshot.detail.clone(),
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    };
    let accepted = if let Some(sink) = sink {
        sink.accept(candidate)
    } else {
        false
    };
    if accepted {
        Some(snapshot.revision)
    } else {
        None
    }
}

/// The output a helper read adds past `after`, as one hub chunk, or `None` when it adds none.
/// A read can return the helper's whole log (a restore replays it from cursor 0): thousands of
/// one-byte keystroke echoes where the remote PTY handed each echo over as its own read.
/// Published one by one, that burst overran every machine subscriber's entry queue at once and
/// closed its socket, so a batch is one publish however it was chunked.
fn new_output(chunks: Vec<ReadChunk>, after: RemoteCursor) -> Option<Vec<u8>> {
    let mut chunks = chunks.into_iter().filter(|chunk| chunk.cursor > after);
    let mut output = chunks.next()?.bytes;
    for chunk in chunks {
        output.extend_from_slice(&chunk.bytes);
    }
    Some(output)
}

async fn acquire_background_slot(
    slots: &Arc<tokio::sync::Semaphore>,
    demand_rx: &mut watch::Receiver<OutputDemand>,
    updates: &mut watch::Receiver<RemoteSessionDetails>,
    generation: u64,
    require_connected: bool,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, BridgeError> {
    tokio::select! {
        biased;
        _ = updates.wait_for(|details| {
            details.generation != generation
                || (require_connected && details.state != RemoteConnectionState::Connected)
        }) => Err(BridgeError::ConnectionClosed),
        _ = demand_rx.wait_for(|d| *d == OutputDemand::Active) => Ok(None),
        permit = Arc::clone(slots).acquire_owned() => Ok(permit.ok()),
    }
}

async fn run(
    e: Arc<Entry>,
    hub: Arc<TerminalOutputHub>,
    connector: Arc<dyn Connector>,
    mut generation: u64,
    mut initial: Option<Arc<dyn Transport>>,
    sink: Arc<parking_lot::RwLock<Option<Arc<dyn AgentStateSink>>>>,
    bg_slots: Arc<tokio::sync::Semaphore>,
    bg_interval: Duration,
) {
    let mut attempts = e.state.lock().details.attempts;
    let mut demand_rx = e.demand.subscribe();
    loop {
        let d = {
            let mut s = e.state.lock();
            if s.details.generation != generation {
                return;
            }
            // A previous transport failure must not mask authentication/expiry on this dial.
            s.details.failure = None;
            s.details.descriptor.clone()
        };
        let mut connect_updates = e.state.lock().updates.subscribe();
        let _connect_bg_permit =
            if initial.is_none() && *demand_rx.borrow_and_update() == OutputDemand::Background {
                match acquire_background_slot(
                    &bg_slots,
                    &mut demand_rx,
                    &mut connect_updates,
                    generation,
                    false,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(_) => return,
                }
            } else {
                None
            };
        let connection = match initial.take() {
            Some(c) => Ok(c),
            None => connector.connect(&d).await,
        };
        let outcome = async {
            let client = connection?;
            client.set_priority((*demand_rx.borrow_and_update()).stream_priority());
            let info = client.describe(&d.target).await?;
            drop(_connect_bg_permit);
            if info.target != d.target {
                return Err(BridgeError::TargetMismatch {
                    expected: Box::new(d.target.clone()),
                    actual: Box::new(info.target),
                });
            }
            if info.exited {
                // The target exited while we were disconnected. Its helper still holds the
                // output produced before the exit (often the reason it exited), so publish that
                // tail once before reporting the target as gone.
                let cursor = e.state.lock().details.descriptor.remote_cursor;
                if let Ok(read) = client.read(&d.target, cursor, RemoteCursor(0)).await {
                    let mut s = e.state.lock();
                    if s.details.generation == generation && read.target == d.target {
                        if read.gap {
                            hub.publish_gap(&d.backend_session_id);
                        }
                        if let Some(output) = new_output(read.chunks, cursor) {
                            hub.publish(&d.backend_session_id, output);
                        }
                        if read.cursor > cursor {
                            s.details.descriptor.remote_cursor = read.cursor;
                        }
                    }
                }
                return Err(BridgeError::RemoteTargetExpired);
            }
            if !client.supports_agent_state() {
                tracing::info!(
                    session_id = %d.backend_session_id,
                    "Remote helper does not advertise agentStateV1; agent state reporting unavailable for this session"
                );
            }
            {
                let _gate = e.control.lock().await;
                let desired_size = {
                    let mut s = e.state.lock();
                    if s.details.generation != generation {
                        return Ok(());
                    }
                    s.transport = Some(client.clone());
                    s.details.pid = Some(info.pid);
                    s.details.state = RemoteConnectionState::Connected;
                    s.details.failure = None;
                    let desired_size = Some(
                        s.pending_size
                            .take()
                            .map(|(c, r, _)| (c, r))
                            .unwrap_or((s.details.descriptor.cols, s.details.descriptor.rows)),
                    );
                    Entry::notify(&s);
                    desired_size
                };
                // Converge the remote PTY onto the last size the daemon knows about
                // before streaming resumes: a reconnect must not leave the remote shell
                // at stale spawn defaults while the pane renders a different grid.
                // This runs while the control gate is still held (state lock released)
                // so a concurrently dispatched newer resize cannot be overwritten by
                // this older desired size, and a failed convergence restores the
                // desired size instead of dropping it.
                if let Some((cols, rows)) = desired_size {
                    if client.resize(&d.target, cols, rows).await.is_ok() {
                        let mut s = e.state.lock();
                        if s.details.generation != generation {
                            return Ok(());
                        }
                        s.details.descriptor.cols = cols;
                        s.details.descriptor.rows = rows;
                        hub.record_resize(&d.backend_session_id, cols, rows);
                        Entry::notify(&s);
                    } else {
                        let mut s = e.state.lock();
                        if s.details.generation == generation {
                            let restore = s
                                .pending_size
                                .as_ref()
                                .is_none_or(|&(_, _, gen)| generation >= gen);
                            if restore {
                                s.pending_size = Some((cols, rows, generation));
                            }
                        }
                    }
                }
            }
            // Subscribe before observing state so control-side failures cannot be lost
            // while the independent reader is in a long poll.
            let mut updates = e.state.lock().updates.subscribe();
            let mut next_background_read_at: Option<tokio::time::Instant> = None;
            loop {
                let demand = *demand_rx.borrow_and_update();
                client.set_priority(demand.stream_priority());
                let _bg_permit = if demand == OutputDemand::Background {
                    if let Some(deadline) = next_background_read_at {
                        tokio::select! {
                            biased;
                            _ = updates.wait_for(|details| {
                                details.generation != generation
                                    || details.state != RemoteConnectionState::Connected
                            }) => return Err(BridgeError::ConnectionClosed),
                            _ = demand_rx.wait_for(|d| *d == OutputDemand::Active) => continue,
                            _ = tokio::time::sleep_until(deadline) => {}
                        }
                    }
                    let permit = acquire_background_slot(
                        &bg_slots,
                        &mut demand_rx,
                        &mut updates,
                        generation,
                        true,
                    )
                    .await?;
                    if permit.is_none() {
                        // Promoted to Active while waiting for a background slot.
                        continue;
                    }
                    permit
                } else {
                    next_background_read_at = None;
                    None
                };
                let (cursor, agent_ack) = {
                    let s = e.state.lock();
                    if s.details.generation != generation {
                        return Ok(());
                    }
                    if s.details.state != RemoteConnectionState::Connected {
                        return Err(BridgeError::ConnectionClosed);
                    }
                    (s.details.descriptor.remote_cursor, s.agent_ack)
                };
                let wait_ms = match demand {
                    OutputDemand::Active => ACTIVE_READ_WAIT_MS,
                    OutputDemand::Background => BACKGROUND_READ_WAIT_MS,
                };
                let read = tokio::select! {
                    biased;
                    _ = updates.wait_for(|details| {
                        details.generation != generation
                            || details.state != RemoteConnectionState::Connected
                    }) => return Err(BridgeError::ConnectionClosed),
                    result = client.read_with_wait(&d.target, cursor, agent_ack, wait_ms) => result?,
                };
                drop(_bg_permit);
                if demand == OutputDemand::Background {
                    next_background_read_at = Some(tokio::time::Instant::now() + bg_interval);
                }
                let mut s = e.state.lock();
                if s.details.generation != generation {
                    return Ok(());
                }
                if read.target != d.target
                    || read.cursor < cursor
                    || read.chunks.windows(2).any(|w| w[0].cursor >= w[1].cursor)
                    || read.chunks.iter().any(|c| c.cursor > read.cursor)
                {
                    return Err(BridgeError::Protocol(
                        "Invalid remote output ordering or identity".into(),
                    ));
                }
                if attempts != 0 {
                    attempts = 0;
                    s.details.attempts = 0;
                }
                if read.gap {
                    hub.publish_gap(&d.backend_session_id);
                    s.details.replay_gap = Some(RemoteReplayGap {
                        requested_after_cursor: cursor,
                        available_from_cursor: read
                            .chunks
                            .first()
                            .map(|c| c.cursor)
                            .unwrap_or(read.cursor),
                    });
                }
                let replies = new_output(read.chunks, cursor)
                    .and_then(|output| {
                        hub.publish_with_replies(&d.backend_session_id, output, None)
                    })
                    .map(|(_chunk, replies)| replies)
                    .unwrap_or_default();
                s.details.descriptor.remote_cursor = read.cursor;
                let ack_before = s.agent_ack;
                if let Some(ref snapshot) = read.agent_state {
                    let sink_guard = sink.read();
                    if let Some(new_ack) = process_agent_snapshot(
                        snapshot,
                        client.supports_agent_state(),
                        &d.backend_session_id,
                        s.agent_ack,
                        sink_guard.as_ref(),
                    ) {
                        s.agent_ack = new_ack;
                    }
                }
                Entry::notify_output(&s, read.gap || s.agent_ack != ack_before);
                drop(s);
                spawn_program_status_replies(&e, generation, replies);
                if read.exited {
                    return Err(BridgeError::RemoteTargetExpired);
                }
            }
        }
        .await;
        let Err(error) = outcome else {
            return;
        };
        // The outage transition must not wait behind the dispatch gate: an in-flight
        // transport write on a dying connection may hold it for the full inner budget,
        // which would stall session state, reconnect scheduling, and queued-input
        // rejection. Correctness is preserved by the state lock plus the dispatch
        // re-check (`check_connected`) every queued op performs under that lock.
        {
            let mut s = e.state.lock();
            if s.details.generation != generation {
                return;
            }
            // Preserve a control-side terminal failure rather than replacing it with EOF.
            let failure = s
                .details
                .failure
                .clone()
                .unwrap_or_else(|| RemoteFailure::from_bridge(&error));
            fail(&mut s, failure.clone());
            if failure.kind != RemoteFailureKind::Transport {
                drop(s);
                if let Some(sink) = sink.read().as_ref() {
                    sink.release(&d.backend_session_id);
                }
                return;
            }
            attempts = attempts.saturating_add(1);
            s.details.attempts = attempts;
            s.details.generation += 1;
            generation = s.details.generation;
            Entry::notify(&s);
            let release_after_retries = attempts >= 3;
            drop(s);
            if release_after_retries {
                if let Some(sink) = sink.read().as_ref() {
                    sink.release(&d.backend_session_id);
                }
            }
        }
        connector.delay(attempts - 1).await;
    }
}

#[cfg(test)]
async fn run_live(
    e: Arc<Entry>,
    hub: Arc<TerminalOutputHub>,
    connector: Arc<dyn Connector>,
    generation: u64,
    client: Arc<dyn Transport>,
    sink: Arc<parking_lot::RwLock<Option<Arc<dyn AgentStateSink>>>>,
    bg_slots: Arc<tokio::sync::Semaphore>,
    bg_interval: Duration,
) {
    if !client.supports_agent_state() {
        tracing::info!(
            session_id = %e.state.lock().details.descriptor.backend_session_id,
            "Remote helper does not advertise agentStateV1; agent state reporting unavailable for this session"
        );
    }
    let d = {
        let mut s = e.state.lock();
        if s.details.generation != generation {
            return;
        }
        s.transport = Some(client.clone());
        s.details.state = RemoteConnectionState::Connected;
        s.details.failure = None;
        Entry::notify(&s);
        s.details.descriptor.clone()
    };

    let pending_size = {
        let mut s = e.state.lock();
        s.pending_size.take()
    };
    if let Some((cols, rows, _)) = pending_size {
        if client.resize(&d.target, cols, rows).await.is_ok() {
            let mut s = e.state.lock();
            if s.details.generation == generation {
                s.details.descriptor.cols = cols;
                s.details.descriptor.rows = rows;
                hub.record_resize(&d.backend_session_id, cols, rows);
                Entry::notify(&s);
            }
        }
    }

    let mut updates = e.state.lock().updates.subscribe();
    let mut demand_rx = e.demand.subscribe();
    let mut next_background_read_at: Option<tokio::time::Instant> = None;
    loop {
        let demand = *demand_rx.borrow_and_update();
        client.set_priority(demand.stream_priority());
        let _bg_permit = if demand == OutputDemand::Background {
            if let Some(deadline) = next_background_read_at {
                tokio::select! {
                    biased;
                    _ = updates.wait_for(|details| {
                        details.generation != generation
                            || details.state != RemoteConnectionState::Connected
                    }) => break,
                    _ = demand_rx.wait_for(|d| *d == OutputDemand::Active) => continue,
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
            match acquire_background_slot(&bg_slots, &mut demand_rx, &mut updates, generation, true)
                .await
            {
                Ok(Some(permit)) => Some(permit),
                Ok(None) => continue,
                Err(_) => break,
            }
        } else {
            next_background_read_at = None;
            None
        };
        let (cursor, agent_ack) = {
            let s = e.state.lock();
            if s.details.generation != generation {
                return;
            }
            if s.details.state != RemoteConnectionState::Connected {
                break;
            }
            (s.details.descriptor.remote_cursor, s.agent_ack)
        };
        let wait_ms = match demand {
            OutputDemand::Active => ACTIVE_READ_WAIT_MS,
            OutputDemand::Background => BACKGROUND_READ_WAIT_MS,
        };
        let read = tokio::select! {
            biased;
            _ = async {
                let _ = updates.wait_for(|details| {
                    details.generation != generation
                        || details.state != RemoteConnectionState::Connected
                }).await;
            } => break,
            result = client.read_with_wait(&d.target, cursor, agent_ack, wait_ms) => match result {
                Ok(r) => r,
                Err(error) => {
                    let mut s = e.state.lock();
                    if s.details.generation == generation {
                        let failure = RemoteFailure::from_bridge(&error);
                        fail(&mut s, failure);
                    }
                    break;
                }
            },
        };
        drop(_bg_permit);
        if demand == OutputDemand::Background {
            next_background_read_at = Some(tokio::time::Instant::now() + bg_interval);
        }

        let mut s = e.state.lock();
        if s.details.generation != generation {
            return;
        }
        if read.target != d.target
            || read.cursor < cursor
            || read.chunks.windows(2).any(|w| w[0].cursor >= w[1].cursor)
            || read.chunks.iter().any(|c| c.cursor > read.cursor)
        {
            let failure = RemoteFailure::new(
                RemoteFailureKind::Protocol,
                "Invalid remote output ordering or identity",
            );
            fail(&mut s, failure);
            return;
        }
        if read.gap {
            hub.publish_gap(&d.backend_session_id);
            s.details.replay_gap = Some(RemoteReplayGap {
                requested_after_cursor: cursor,
                available_from_cursor: read.chunks.first().map(|c| c.cursor).unwrap_or(read.cursor),
            });
        }
        let replies = new_output(read.chunks, cursor)
            .and_then(|output| hub.publish_with_replies(&d.backend_session_id, output, None))
            .map(|(_chunk, replies)| replies)
            .unwrap_or_default();
        s.details.descriptor.remote_cursor = read.cursor;
        let ack_before = s.agent_ack;
        if let Some(ref snapshot) = read.agent_state {
            let sink_guard = sink.read();
            if let Some(new_ack) = process_agent_snapshot(
                snapshot,
                client.supports_agent_state(),
                &d.backend_session_id,
                s.agent_ack,
                sink_guard.as_ref(),
            ) {
                s.agent_ack = new_ack;
            }
        }
        Entry::notify_output(&s, read.gap || s.agent_ack != ack_before);
        if read.exited {
            let failure = RemoteFailure::new(RemoteFailureKind::Expired, "Remote target exited");
            fail(&mut s, failure);
            return;
        }
        drop(s);
        spawn_program_status_replies(&e, generation, replies);
    }
    // Imported transports need the same recovery owner as newly dialed ones.
    // Do not wait for the control gate: a failed write may still hold it.
    let next_generation = {
        let mut s = e.state.lock();
        if s.details.generation != generation
            || !s
                .details
                .failure
                .as_ref()
                .is_some_and(|failure| failure.kind == RemoteFailureKind::Transport)
        {
            return;
        }
        s.details.generation += 1;
        s.details.attempts = 1;
        Entry::notify(&s);
        s.details.generation
    };
    connector.delay(0).await;
    run(
        e,
        hub,
        connector,
        next_generation,
        None,
        sink,
        bg_slots,
        bg_interval,
    )
    .await;
}

async fn queue_worker(
    mut rx: mpsc::UnboundedReceiver<RemoteCommand>,
    entry_weak: Weak<Entry>,
    hub: Arc<TerminalOutputHub>,
) {
    struct PermitGuard {
        permits: Arc<parking_lot::Mutex<QueuePermits>>,
        entries: usize,
        bytes: usize,
    }
    impl Drop for PermitGuard {
        fn drop(&mut self) {
            if self.entries > 0 || self.bytes > 0 {
                let mut p = self.permits.lock();
                p.allocated_entries = p.allocated_entries.saturating_sub(self.entries);
                p.allocated_bytes = p.allocated_bytes.saturating_sub(self.bytes);
            }
        }
    }

    let mut pending = std::collections::VecDeque::new();
    loop {
        let cmd = if let Some(cmd) = pending.pop_front() {
            cmd
        } else {
            match rx.recv().await {
                Some(cmd) => cmd,
                None => break,
            }
        };

        let Some(e) = entry_weak.upgrade() else {
            break;
        };

        let _guard = PermitGuard {
            permits: e.queue_permits.clone(),
            entries: 1,
            bytes: cmd.bytes,
        };

        if cmd.reply.is_closed() {
            continue;
        }

        let gate = tokio::time::timeout_at(cmd.dispatch_deadline, e.control.lock()).await;
        let Ok(_gate) = gate else {
            let _ = cmd.reply.send(Err(RemoteFailure::new(
                RemoteFailureKind::Busy,
                "Remote input queue deadline exceeded; input was not sent",
            )));
            continue;
        };
        if tokio::time::Instant::now() >= cmd.dispatch_deadline {
            let _ = cmd.reply.send(Err(RemoteFailure::new(
                RemoteFailureKind::Busy,
                "Remote input queue deadline exceeded; input was not sent",
            )));
            continue;
        }
        if cmd.reply.is_closed() {
            continue;
        }

        let (client, target) = {
            let mut s = e.state.lock();
            if let Err(error) = check_connected(&s, cmd.generation) {
                if let RemoteCommandKind::Resize(cols, rows) = cmd.kind {
                    // Only a same-generation outage may retain the desired geometry:
                    // a stale-generation op must never seed pending_size, otherwise
                    // its old geometry is replayed onto the next connection and can
                    // regress geometry the newer generation already applied.
                    if error.kind == RemoteFailureKind::Disconnected {
                        let overwrite = s
                            .pending_size
                            .as_ref()
                            .is_none_or(|&(_, _, gen)| cmd.generation >= gen);
                        if overwrite {
                            s.pending_size = Some((cols, rows, cmd.generation));
                        }
                    }
                }
                let _ = cmd.reply.send(Err(error));
                continue;
            }
            (
                s.transport.clone().unwrap(),
                s.details.descriptor.target.clone(),
            )
        };

        let mut batched_writes = Vec::new();
        let mut total_bytes = 0;
        if let RemoteCommandKind::Write(ref bytes) = cmd.kind {
            total_bytes = bytes.len();
            while batched_writes.len() < 8 {
                let candidate = if let Some(c) = pending.pop_front() {
                    Some(c)
                } else {
                    rx.try_recv().ok()
                };
                let Some(candidate) = candidate else {
                    break;
                };

                if candidate.reply.is_closed() {
                    drop(PermitGuard {
                        permits: e.queue_permits.clone(),
                        entries: 1,
                        bytes: candidate.bytes,
                    });
                    continue;
                }

                let matches = match candidate.kind {
                    RemoteCommandKind::Write(ref b) => {
                        candidate.generation == cmd.generation
                            && tokio::time::Instant::now() < candidate.dispatch_deadline
                            && total_bytes.saturating_add(b.len()) <= MAX_PENDING_BYTES
                    }
                    _ => false,
                };

                if matches {
                    if let RemoteCommandKind::Write(ref b) = candidate.kind {
                        total_bytes += b.len();
                    }
                    batched_writes.push(candidate);
                } else {
                    pending.push_front(candidate);
                    break;
                }
            }
        }

        let batch_bytes: usize = batched_writes.iter().map(|c| c.bytes).sum();
        let _batch_guard = PermitGuard {
            permits: e.queue_permits.clone(),
            entries: batched_writes.len(),
            bytes: batch_bytes,
        };

        let result = match cmd.kind {
            RemoteCommandKind::Write(ref bytes) => {
                if batched_writes.is_empty() {
                    client.write(&target, bytes).await
                } else {
                    let mut combined = Vec::with_capacity(total_bytes);
                    combined.extend_from_slice(bytes);
                    for drained in &batched_writes {
                        if let RemoteCommandKind::Write(ref b) = drained.kind {
                            combined.extend_from_slice(b);
                        }
                    }
                    client.write(&target, &combined).await
                }
            }
            RemoteCommandKind::Resize(cols, rows) => client.resize(&target, cols, rows).await,
        };

        let mut s = e.state.lock();
        let outcome = match result {
            Ok(()) => {
                if let RemoteCommandKind::Resize(cols, rows) = cmd.kind {
                    s.details.descriptor.cols = cols;
                    s.details.descriptor.rows = rows;
                    let clear = s
                        .pending_size
                        .as_ref()
                        .is_none_or(|&(_, _, gen)| cmd.generation >= gen);
                    if clear {
                        s.pending_size = None;
                    }
                    hub.record_resize(&s.details.descriptor.backend_session_id, cols, rows);
                    Entry::notify(&s);
                }
                Ok(())
            }
            Err(error) => {
                let failure = RemoteFailure::from_bridge(&error);
                if let RemoteCommandKind::Resize(cols, rows) = cmd.kind {
                    let overwrite = s
                        .pending_size
                        .as_ref()
                        .is_none_or(|&(_, _, gen)| cmd.generation >= gen);
                    if overwrite {
                        s.pending_size = Some((cols, rows, cmd.generation));
                    }
                }
                fail(&mut s, failure.clone());
                Err(failure)
            }
        };

        let _ = cmd.reply.send(outcome.clone());
        for drained in batched_writes {
            let _ = drained.reply.send(outcome.clone());
        }
    }
}

/// Cleans a remote replay in place and remaps the segment offsets onto the cleaned bytes.
///
/// Segments address the flat history by byte offset, so offsets and bytes must move together:
/// removing bytes from the middle would otherwise leave a later segment pointing at the wrong
/// place, and `feed_attachment_history` would resize the parser for one segment while feeding it
/// another's bytes. `removed` is ascending and disjoint, so subtracting the bytes removed before
/// an offset yields a monotone map that preserves the partition.
pub(crate) fn clean_replay(
    attachment: &mut crate::terminal::output_hub::SessionAttachment,
    ranges: Vec<crate::terminal::output_hub::HistoryRange>,
    after_sequence: Option<u64>,
) -> Vec<crate::terminal::output_hub::HistoryRange> {
    let start = attachment.snapshot.history_start_sequence;
    clean_replay_history(
        &mut attachment.snapshot.history,
        start,
        ranges,
        after_sequence,
    )
}

/// [`clean_replay`] for history read without an attachment (the grid mirror's deep-scroll parse).
pub(crate) fn clean_replay_history(
    history: &mut Vec<u8>,
    history_start_sequence: Option<u64>,
    ranges: Vec<crate::terminal::output_hub::HistoryRange>,
    after_sequence: Option<u64>,
) -> Vec<crate::terminal::output_hub::HistoryRange> {
    use crate::terminal::output_hub::{retained_history, HistoryRange};

    let original = std::mem::take(history);
    let cleanup =
        retained_history::ReplayCleanup::for_request(after_sequence, history_start_sequence);
    let (cleaned, removed) = retained_history::clean_replay_bytes(&original, cleanup);
    if removed.is_empty() {
        *history = original;
        return ranges;
    }
    // Bytes removed strictly before `offset`; the part of a run `offset` falls inside also
    // counts, because those bytes precede it in the cleaned buffer.
    let shifted = |offset: usize| -> usize {
        removed
            .iter()
            .map(|(start, len)| {
                let end = start + len;
                if offset >= end {
                    *len
                } else {
                    offset.saturating_sub(*start)
                }
            })
            .sum()
    };
    *history = cleaned;
    ranges
        .into_iter()
        .map(|range| HistoryRange {
            cols: range.cols,
            rows: range.rows,
            start: range.start - shifted(range.start),
            // A segment wholly inside a removed run collapses to empty. Keeping it is
            // deliberate: the hub emits empty ranges of its own to carry geometry, and
            // dropping one here would change which size the parser ends at.
            end: (range.end - shifted(range.end)).max(range.start - shifted(range.start)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scoped_contracts::Epoch;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct TestTransport {
        reads: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<ReadResult, BridgeError>>>,
        describes: AtomicUsize,
        writes: AtomicUsize,
        resizes: AtomicUsize,
        stops: AtomicUsize,
        bridge_client: Option<SshBridgeClient>,
    }

    impl Transport for TestTransport {
        fn describe<'a>(&'a self, t: &'a TargetRef) -> Rpc<'a, DescribeResult> {
            self.describes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(DescribeResult {
                    target: t.clone(),
                    pid: RemotePid(11111),
                    cwd: "/project".into(),
                    cols: 80,
                    rows: 24,
                    cursor: RemoteCursor(0),
                    exited: false,
                })
            })
        }

        fn read<'a>(
            &'a self,
            _: &'a TargetRef,
            _: RemoteCursor,
            _: RemoteCursor,
        ) -> Rpc<'a, ReadResult> {
            Box::pin(async move {
                self.reads
                    .lock()
                    .await
                    .recv()
                    .await
                    .expect("channel retained")
            })
        }

        fn write<'a>(&'a self, _: &'a TargetRef, _: &'a [u8]) -> Rpc<'a, ()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }

        fn resize<'a>(&'a self, _: &'a TargetRef, _: u16, _: u16) -> Rpc<'a, ()> {
            self.resizes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }

        fn stop<'a>(&'a self, _: &'a TargetRef) -> Rpc<'a, ()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }

        fn as_ssh_bridge(&self) -> Option<&SshBridgeClient> {
            self.bridge_client.as_ref()
        }
    }

    struct NonConnectingDialer {
        calls: AtomicUsize,
    }

    impl Connector for NonConnectingDialer {
        fn connect<'a>(&'a self, _: &'a RemoteSessionDescriptor) -> Rpc<'a, Arc<dyn Transport>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Err(BridgeError::ConnectionClosed) })
        }

        fn delay(&self, _: u32) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
    }

    fn sample_descriptor(session_id: &str, cursor: u64) -> RemoteSessionDescriptor {
        RemoteSessionDescriptor {
            backend_session_id: session_id.to_string(),
            target: TargetRef {
                host_id: "test-host".to_string(),
                owner_id: "test-owner".to_string(),
                epoch: Epoch(42),
                backend_session_id: "remote-target-id".to_string(),
            },
            config: RemoteSessionConfig {
                host: SshHost {
                    os: None,
                    id: "test-host".to_string(),
                    label: "test-host".to_string(),
                    hostname: "127.0.0.1".to_string(),
                    username: None,
                    port: None,
                    identity_file: None,
                    jump_host: None,
                    source: crate::ssh::SshHostSource::Config,
                    auth_method: crate::ssh::SshAuthMethod::Agent,
                    disabled: None,
                    shell: None,
                },
                environment: RemoteEnvironment {
                    os: None,
                    platform: crate::ssh::runtime::RemotePlatform::Posix,
                    executor: crate::ssh::runtime::RemoteExecutor::Sh,
                    version: "test".to_string(),
                    home: "/home".to_string(),
                    temp: "/tmp".to_string(),
                    git: true,
                },
                helper: HelperLocation {
                    executable: "/bin/helper".to_string(),
                    root: "/tmp".to_string(),
                },
                project_id: "proj".to_string(),
                project_path: "/proj".to_string(),
                worktree: None,
                agent_identity: None,
            },
            client_request_id: "req-123".to_string(),
            remote_cursor: RemoteCursor(cursor),
            cols: 100,
            rows: 30,
        }
    }

    fn sample_details(cursor: u64) -> RemoteSessionDetails {
        RemoteSessionDetails {
            descriptor: sample_descriptor("sess-status", cursor),
            state: RemoteConnectionState::Connected,
            generation: 3,
            attempts: 0,
            failure: None,
            replay_gap: None,
            pid: Some(RemotePid(7)),
        }
    }

    #[test]
    fn status_publication_skips_cursor_only_reads_and_wakes_once_per_transition() {
        let (tx, mut rx) = watch::channel(sample_details(0));
        let mut next = sample_details(0);
        for cursor in 1..=1000 {
            next.descriptor.remote_cursor = RemoteCursor(cursor);
            assert!(!publish_output_details(&tx, &next, false));
        }
        assert!(
            !rx.has_changed().unwrap(),
            "cursor-only reads must not wake receivers"
        );
        assert_eq!(rx.borrow().descriptor.remote_cursor, RemoteCursor(1000));

        next.state = RemoteConnectionState::Reconnecting;
        next.descriptor.remote_cursor = RemoteCursor(1001);
        assert!(publish_output_details(&tx, &next, false));
        assert!(rx.has_changed().unwrap());
        assert_eq!(
            rx.borrow_and_update().state,
            RemoteConnectionState::Reconnecting
        );
        assert!(!publish_output_details(&tx, &next, false));
        assert!(
            !rx.has_changed().unwrap(),
            "a repeated state must not wake again"
        );

        next.replay_gap = Some(RemoteReplayGap {
            requested_after_cursor: RemoteCursor(1001),
            available_from_cursor: RemoteCursor(1005),
        });
        assert!(publish_output_details(&tx, &next, false));
        assert_eq!(rx.borrow_and_update().replay_gap, next.replay_gap);
        assert!(
            publish_output_details(&tx, &next, true),
            "forced publication always wakes"
        );
        assert!(rx.has_changed().unwrap());
    }

    fn status_read(target: &TargetRef, cursor: u64, gap: bool) -> ReadResult {
        ReadResult {
            target: target.clone(),
            pid: RemotePid(777),
            cwd: "/proj".into(),
            cursor: RemoteCursor(cursor),
            after_sequence: cursor,
            gap,
            exited: false,
            chunks: vec![ReadChunk {
                cursor: RemoteCursor(cursor),
                sequence: cursor,
                data_base64: String::new(),
                bytes: format!("c{cursor};").into_bytes(),
            }],
            agent_state: None,
        }
    }

    #[tokio::test]
    async fn remote_status_stream_is_not_woken_by_cursor_only_reads() {
        let hub = Arc::new(TerminalOutputHub::default());
        let runtime = RemoteRuntime::with_connector(
            hub.clone(),
            Arc::new(NonConnectingDialer {
                calls: AtomicUsize::new(0),
            }),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(TestTransport {
            reads: tokio::sync::Mutex::new(rx),
            describes: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            resizes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            bridge_client: None,
        });
        let descriptor = sample_descriptor("sess-status", 0);
        let target = descriptor.target.clone();
        runtime
            .import_transferred(
                RemoteExportState {
                    descriptor,
                    generation: 1,
                    pending_size: None,
                    pid: Some(RemotePid(777)),
                    bridge_transfer: None,
                },
                Some(transport),
            )
            .expect("live import");
        let mut output = hub
            .subscribe_with_sequence("sess-status", None)
            .expect("hub session")
            .receiver;
        async fn next_chunk(
            output: &mut tokio::sync::broadcast::Receiver<crate::terminal::output_hub::OutputChunk>,
        ) -> crate::terminal::output_hub::OutputChunk {
            tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .expect("output deadline")
                .expect("output channel")
        }

        // The first read proves the pump finished its connect-time publications.
        tx.send(Ok(status_read(&target, 1, false))).unwrap();
        while &*next_chunk(&mut output).await.bytes != b"c1;" {}
        let mut status = runtime.subscribe_status("sess-status").unwrap();
        let mut all = runtime.subscribe("sess-status").unwrap();
        all.borrow_and_update();

        for cursor in 2..=1001 {
            tx.send(Ok(status_read(&target, cursor, false))).unwrap();
            assert_eq!(
                &*next_chunk(&mut output).await.bytes,
                format!("c{cursor};").as_bytes()
            );
        }
        // `details` takes the session lock the pump publishes under, so the last read is settled.
        let details = runtime.details("sess-status").unwrap();
        assert_eq!(details.descriptor.remote_cursor, RemoteCursor(1001));
        assert!(
            !status.has_changed().unwrap(),
            "1000 cursor-only reads woke the status stream"
        );
        assert_eq!(status.borrow().descriptor.remote_cursor, RemoteCursor(1001));
        assert!(
            all.has_changed().unwrap(),
            "exact-cursor subscribers still see every read"
        );

        // A replay gap is a transition: exactly one wakeup carrying the gap and the exact cursor.
        tx.send(Ok(status_read(&target, 1010, true))).unwrap();
        loop {
            if !next_chunk(&mut output).await.bytes.is_empty() {
                break;
            }
        }
        runtime.details("sess-status").unwrap();
        assert!(status.has_changed().unwrap());
        let gap = status.borrow_and_update().clone();
        assert_eq!(gap.descriptor.remote_cursor, RemoteCursor(1010));
        assert_eq!(
            gap.replay_gap,
            Some(RemoteReplayGap {
                requested_after_cursor: RemoteCursor(1001),
                available_from_cursor: RemoteCursor(1010),
            })
        );
        assert!(
            !status.has_changed().unwrap(),
            "a transition must wake exactly once"
        );
    }

    /// A restore replays the helper's whole log in one read, often thousands of one-byte echoes.
    /// That read must reach a machine subscriber as one entry: published chunk by chunk it
    /// overflowed the subscriber's entry queue before the socket could drain a single frame.
    #[tokio::test]
    async fn a_read_of_many_tiny_chunks_reaches_a_machine_subscriber_whole() {
        let hub = Arc::new(TerminalOutputHub::default());
        let runtime = RemoteRuntime::with_connector(
            hub.clone(),
            Arc::new(NonConnectingDialer {
                calls: AtomicUsize::new(0),
            }),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(TestTransport {
            reads: tokio::sync::Mutex::new(rx),
            describes: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            resizes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            bridge_client: None,
        });
        let descriptor = sample_descriptor("sess-burst", 0);
        let target = descriptor.target.clone();
        runtime.insert(descriptor, Some(transport)).expect("insert");
        let mut machine = hub
            .subscribe_machine("sess-burst", None)
            .expect("hub session")
            .expect("attach admitted");

        // Twice the machine queue's entry capacity, each chunk one byte.
        let burst = 2048u64;
        tx.send(Ok(ReadResult {
            target,
            pid: RemotePid(777),
            cwd: "/proj".into(),
            cursor: RemoteCursor(burst),
            after_sequence: 0,
            gap: false,
            exited: false,
            chunks: (1..=burst)
                .map(|cursor| ReadChunk {
                    cursor: RemoteCursor(cursor),
                    sequence: cursor,
                    data_base64: String::new(),
                    bytes: vec![b'x'],
                })
                .collect(),
            agent_state: None,
        }))
        .unwrap();

        let expected = vec![b'x'; burst as usize];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let output = machine
                    .receiver
                    .recv()
                    .await
                    .expect("the burst must not overflow the machine queue");
                if *output.value.bytes == *expected {
                    break;
                }
            }
        })
        .await
        .expect("the burst reaches the machine subscriber");
        assert_eq!(
            runtime
                .details("sess-burst")
                .unwrap()
                .descriptor
                .remote_cursor,
            RemoteCursor(burst)
        );
    }

    #[tokio::test]
    async fn test_remote_runtime_export_and_live_import_roundtrip() {
        let hub = Arc::new(TerminalOutputHub::default());
        let dialer = Arc::new(NonConnectingDialer {
            calls: AtomicUsize::new(0),
        });
        let runtime = RemoteRuntime::with_connector(hub.clone(), dialer.clone());

        let (_tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(TestTransport {
            reads: tokio::sync::Mutex::new(rx),
            describes: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            resizes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            bridge_client: None,
        });

        // Seed session directly into runtime
        let d = sample_descriptor("sess-roundtrip", 55);
        runtime
            .insert(d.clone(), Some(transport.clone()))
            .expect("insert");

        // Set specific generation and pending_size
        let entry = runtime.entry("sess-roundtrip").unwrap();
        {
            let mut s = entry.state.lock();
            s.details.generation = 9;
            s.pending_size = Some((110, 35, 9));
            s.details.pid = Some(RemotePid(777));
        }

        // Export session
        let exported = runtime
            .export_for_transfer("sess-roundtrip")
            .await
            .expect("export");
        assert_eq!(exported.descriptor.backend_session_id, "sess-roundtrip");
        assert_eq!(exported.descriptor.remote_cursor, RemoteCursor(55));
        assert_eq!(exported.descriptor.cols, 100);
        assert_eq!(exported.descriptor.rows, 30);
        assert_eq!(exported.generation, 9);
        assert_eq!(exported.pending_size, Some((110, 35, 9)));
        assert_eq!(exported.pid, Some(RemotePid(777)));
        assert_eq!(exported.descriptor.target.epoch, Epoch(42));

        // Create successor runtime sharing the same output hub
        let successor_dialer = Arc::new(NonConnectingDialer {
            calls: AtomicUsize::new(0),
        });
        let successor = RemoteRuntime::with_connector(hub.clone(), successor_dialer.clone());

        // Setup imported transport
        let (tx2, rx2) = mpsc::unbounded_channel();
        let imported_transport = Arc::new(TestTransport {
            reads: tokio::sync::Mutex::new(rx2),
            describes: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            resizes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            bridge_client: None,
        });

        // Live import into successor
        successor
            .import_transferred(exported, Some(imported_transport.clone()))
            .expect("live_import");

        // Verify live import invariants:
        // 1. Never reconnected
        assert_eq!(successor_dialer.calls.load(Ordering::SeqCst), 0);
        // 2. Preserved generation and cursor exactly
        let details = successor.details("sess-roundtrip").expect("details");
        assert_eq!(details.generation, 9);
        assert_eq!(details.descriptor.remote_cursor, RemoteCursor(55));
        assert_eq!(details.state, RemoteConnectionState::Connected);
        assert_eq!(details.pid, Some(RemotePid(777)));

        // 3. Output stream resumes from exact cursor
        tx2.send(Ok(ReadResult {
            target: details.descriptor.target.clone(),
            pid: RemotePid(777),
            cwd: "/proj".into(),
            cursor: RemoteCursor(56),
            after_sequence: 0,
            gap: false,
            exited: false,
            chunks: vec![ReadChunk {
                cursor: RemoteCursor(56),
                sequence: 1,
                data_base64: "".into(),
                bytes: b"hello live import".to_vec(),
            }],
            agent_state: None,
        }))
        .unwrap();

        // Wait for update
        let mut sub = successor.subscribe("sess-roundtrip").unwrap();
        let updated = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let d = sub.borrow_and_update().clone();
                if d.descriptor.remote_cursor == RemoteCursor(56) {
                    return d;
                }
                sub.changed().await.unwrap();
            }
        })
        .await
        .expect("cursor updated");

        assert_eq!(updated.descriptor.remote_cursor, RemoteCursor(56));

        // 4. Output appeared in existing output hub
        let attachment = hub
            .subscribe_with_sequence("sess-roundtrip", None)
            .expect("attachment");
        assert!(attachment
            .snapshot
            .history
            .windows(b"hello live import".len())
            .any(|w| w == b"hello live import"));
    }

    #[cfg(windows)]
    fn canonical_powershell_path() -> String {
        let sys_root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("SYSTEMROOT"))
            .unwrap_or_else(|_| "C:\\Windows".to_string());
        format!("{sys_root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
    }

    fn spawn_cat_child() -> tokio::process::Child {
        #[cfg(unix)]
        {
            tokio::process::Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        }
        #[cfg(windows)]
        {
            let exe = canonical_powershell_path();
            tokio::process::Command::new(exe)
                .args([
                    "-NoProfile",
                    "-Command",
                    "$in = [Console]::OpenStandardInput(); $out = [Console]::OpenStandardOutput(); $buf = New-Object byte[] 4096; while(($n = $in.Read($buf, 0, 4096)) -gt 0) { $out.Write($buf, 0, $n); $out.Flush() }; (New-Object System.Threading.ManualResetEvent($false)).WaitOne()",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        }
    }

    #[cfg(windows)]
    struct OwnedProcessGuard {
        pid: u32,
        handle: *mut std::ffi::c_void,
        expected_exe_path: String,
        verified: bool,
    }

    #[cfg(windows)]
    impl OwnedProcessGuard {
        fn from_child(child: &tokio::process::Child, expected_exe_path: String) -> Self {
            #[link(name = "kernel32")]
            extern "system" {
                fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
                fn QueryFullProcessImageNameW(
                    process: *mut std::ffi::c_void,
                    flags: u32,
                    exe_name: *mut u16,
                    size: *mut u32,
                ) -> i32;
            }
            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
            const PROCESS_TERMINATE: u32 = 0x0001;
            const SYNCHRONIZE: u32 = 0x00100000;

            let pid = child.id().expect("child pid");
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            assert!(!handle.is_null(), "OpenProcess failed for PID {pid}");

            let mut guard = Self {
                pid,
                handle,
                expected_exe_path,
                verified: false,
            };

            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let ok =
                unsafe { QueryFullProcessImageNameW(guard.handle, 0, buf.as_mut_ptr(), &mut size) };
            assert_ne!(ok, 0, "QueryFullProcessImageNameW failed for PID {pid}");
            let image_name = String::from_utf16_lossy(&buf[..size as usize]);
            assert!(
                image_name.eq_ignore_ascii_case(&guard.expected_exe_path),
                "Process image path mismatch: expected '{}', got '{image_name}'",
                guard.expected_exe_path
            );

            guard.verified = true;
            guard
        }

        fn assert_still_alive(&self) {
            #[link(name = "kernel32")]
            extern "system" {
                fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
            }
            const STILL_ACTIVE: u32 = 259;
            let mut exit_code = 0u32;
            let ok = unsafe { GetExitCodeProcess(self.handle, &mut exit_code) };
            assert_ne!(ok, 0, "GetExitCodeProcess failed for PID {}", self.pid);
            assert_eq!(
                exit_code, STILL_ACTIVE,
                "Process {} exited prematurely with code {exit_code}",
                self.pid
            );
        }

        fn terminate_and_wait(mut self) {
            #[link(name = "kernel32")]
            extern "system" {
                fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
                fn WaitForSingleObject(handle: *mut std::ffi::c_void, ms: u32) -> u32;
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                fn QueryFullProcessImageNameW(
                    process: *mut std::ffi::c_void,
                    flags: u32,
                    exe_name: *mut u16,
                    size: *mut u32,
                ) -> i32;
            }
            const WAIT_OBJECT_0: u32 = 0;

            if self.handle.is_null() {
                return;
            }

            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let ok =
                unsafe { QueryFullProcessImageNameW(self.handle, 0, buf.as_mut_ptr(), &mut size) };
            assert_ne!(
                ok, 0,
                "QueryFullProcessImageNameW failed before terminate for PID {}",
                self.pid
            );
            let image_name = String::from_utf16_lossy(&buf[..size as usize]);
            assert!(
                image_name.eq_ignore_ascii_case(&self.expected_exe_path),
                "Process image mismatch before terminate: expected '{}', got '{image_name}'",
                self.expected_exe_path
            );

            let term_ok = unsafe { TerminateProcess(self.handle, 1) };
            assert_ne!(term_ok, 0, "TerminateProcess failed for PID {}", self.pid);
            let wait_res = unsafe { WaitForSingleObject(self.handle, 5000) };
            assert_eq!(
                wait_res, WAIT_OBJECT_0,
                "WaitForSingleObject timed out (result: {wait_res}) for PID {}",
                self.pid
            );
            let close_ok = unsafe { CloseHandle(self.handle) };
            assert_ne!(close_ok, 0, "CloseHandle failed for PID {}", self.pid);
            self.handle = std::ptr::null_mut();
        }
    }

    #[cfg(windows)]
    impl Drop for OwnedProcessGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                #[link(name = "kernel32")]
                extern "system" {
                    fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
                    fn WaitForSingleObject(handle: *mut std::ffi::c_void, ms: u32) -> u32;
                    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                    fn QueryFullProcessImageNameW(
                        process: *mut std::ffi::c_void,
                        flags: u32,
                        exe_name: *mut u16,
                        size: *mut u32,
                    ) -> i32;
                }
                const WAIT_OBJECT_0: u32 = 0;

                if self.verified {
                    let mut buf = [0u16; 1024];
                    let mut size = buf.len() as u32;
                    let ok = unsafe {
                        QueryFullProcessImageNameW(self.handle, 0, buf.as_mut_ptr(), &mut size)
                    };
                    if ok == 0 {
                        eprintln!("[OwnedProcessGuard::drop] QueryFullProcessImageNameW failed for PID {}", self.pid);
                    } else {
                        let image_name = String::from_utf16_lossy(&buf[..size as usize]);
                        if !image_name.eq_ignore_ascii_case(&self.expected_exe_path) {
                            eprintln!(
                                "[OwnedProcessGuard::drop] Image mismatch for PID {}: expected '{}', got '{}'",
                                self.pid, self.expected_exe_path, image_name
                            );
                        } else {
                            let term_ok = unsafe { TerminateProcess(self.handle, 1) };
                            if term_ok == 0 {
                                eprintln!(
                                    "[OwnedProcessGuard::drop] TerminateProcess failed for PID {}",
                                    self.pid
                                );
                            } else {
                                let wait_res = unsafe { WaitForSingleObject(self.handle, 5000) };
                                if wait_res != WAIT_OBJECT_0 {
                                    eprintln!(
                                        "[OwnedProcessGuard::drop] WaitForSingleObject wait timeout/failure (result {wait_res}) for PID {}",
                                        self.pid
                                    );
                                }
                            }
                        }
                    }
                }
                let close_ok = unsafe { CloseHandle(self.handle) };
                if close_ok == 0 {
                    eprintln!(
                        "[OwnedProcessGuard::drop] CloseHandle failed for PID {}",
                        self.pid
                    );
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
    /// Records the bytes written to the remote target so a test can await them.
    struct WriteCapturingTransport {
        reads: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<ReadResult, BridgeError>>>,
        written: mpsc::UnboundedSender<Vec<u8>>,
    }

    impl Transport for WriteCapturingTransport {
        fn describe<'a>(&'a self, t: &'a TargetRef) -> Rpc<'a, DescribeResult> {
            Box::pin(async move {
                Ok(DescribeResult {
                    target: t.clone(),
                    pid: RemotePid(11111),
                    cwd: "/project".into(),
                    cols: 80,
                    rows: 24,
                    cursor: RemoteCursor(0),
                    exited: false,
                })
            })
        }

        fn read<'a>(
            &'a self,
            _: &'a TargetRef,
            _: RemoteCursor,
            _: RemoteCursor,
        ) -> Rpc<'a, ReadResult> {
            Box::pin(async move {
                self.reads
                    .lock()
                    .await
                    .recv()
                    .await
                    .expect("channel retained")
            })
        }

        fn write<'a>(&'a self, _: &'a TargetRef, bytes: &'a [u8]) -> Rpc<'a, ()> {
            let _ = self.written.send(bytes.to_vec());
            Box::pin(async move { Ok(()) })
        }

        fn resize<'a>(&'a self, _: &'a TargetRef, _: u16, _: u16) -> Rpc<'a, ()> {
            Box::pin(async move { Ok(()) })
        }

        fn stop<'a>(&'a self, _: &'a TargetRef) -> Rpc<'a, ()> {
            Box::pin(async move { Ok(()) })
        }
    }

    /// An SSH bridge session answers the OSC 7501 query itself: the helper keeps no mirror.
    #[tokio::test]
    async fn program_status_ssh_query_reply_is_written_to_the_remote_target() {
        let hub = Arc::new(TerminalOutputHub::default());
        let runtime = RemoteRuntime::with_connector(
            hub.clone(),
            Arc::new(NonConnectingDialer {
                calls: AtomicUsize::new(0),
            }),
        );
        let (_unused_tx, unused_rx) = mpsc::unbounded_channel();
        let placeholder = Arc::new(TestTransport {
            reads: tokio::sync::Mutex::new(unused_rx),
            describes: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            resizes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            bridge_client: None,
        });
        runtime
            .insert(sample_descriptor("ssh-query", 0), Some(placeholder))
            .expect("insert");
        let exported = runtime
            .export_for_transfer("ssh-query")
            .await
            .expect("export");
        let target = exported.descriptor.target.clone();

        let successor = RemoteRuntime::with_connector(
            hub.clone(),
            Arc::new(NonConnectingDialer {
                calls: AtomicUsize::new(0),
            }),
        );
        let (reads_tx, reads_rx) = mpsc::unbounded_channel();
        let (written_tx, mut written_rx) = mpsc::unbounded_channel();
        let transport = Arc::new(WriteCapturingTransport {
            reads: tokio::sync::Mutex::new(reads_rx),
            written: written_tx,
        });
        successor
            .import_transferred(exported, Some(transport))
            .expect("live import");

        reads_tx
            .send(Ok(ReadResult {
                target,
                pid: RemotePid(11111),
                cwd: "/proj".into(),
                cursor: RemoteCursor(1),
                after_sequence: 0,
                gap: false,
                exited: false,
                chunks: vec![ReadChunk {
                    cursor: RemoteCursor(1),
                    sequence: 1,
                    data_base64: String::new(),
                    bytes: b"\x1b]7501;?\x1b\\".to_vec(),
                }],
                agent_state: None,
            }))
            .unwrap();

        let written = tokio::time::timeout(Duration::from_secs(2), written_rx.recv())
            .await
            .expect("reply written within the bound")
            .expect("transport retained");
        assert!(written.starts_with(b"\x1b]7501;?:states="), "{written:?}");
        assert!(written_rx.try_recv().is_err(), "exactly one reply");
    }

    #[tokio::test]
    async fn test_remote_runtime_poisoned_bridge_export_rejected() {
        let hub = Arc::new(TerminalOutputHub::default());
        let dialer = Arc::new(NonConnectingDialer {
            calls: AtomicUsize::new(0),
        });
        let runtime = RemoteRuntime::with_connector(hub.clone(), dialer.clone());

        let child1 = spawn_cat_child();
        let child2 = spawn_cat_child();
        #[cfg(windows)]
        let guard1 = OwnedProcessGuard::from_child(&child1, canonical_powershell_path());
        #[cfg(windows)]
        let guard2 = OwnedProcessGuard::from_child(&child2, canonical_powershell_path());

        let mut ctrl = BridgeConnection::from_child(child1).unwrap();
        let rdr = BridgeConnection::from_child(child2).unwrap();

        // Poison control connection
        ctrl.poison_for_test();

        let bridge = SshBridgeClient {
            control: Arc::new(tokio::sync::Mutex::new(ctrl)),
            reader: Arc::new(tokio::sync::Mutex::new(rdr)),
            reader_priority: None,
            host_id: "test-host".into(),
            owner_id: "test-owner".into(),
            epoch: Epoch(1),
            handshake: HandshakeResult {
                protocol: PROTOCOL_VERSION,
                capabilities: vec!["sshHelperV1".into()],
                host_id: "test-host".into(),
                owner_id: "test-owner".into(),
                epoch: Epoch(1),
                os: "posix".into(),
                arch: "arm64".into(),
            },
        };

        let d = sample_descriptor("sess-poisoned", 0);
        let bridge_arc = Arc::new(bridge);
        runtime.insert(d, Some(bridge_arc.clone())).expect("insert");
        {
            let e = runtime.entry("sess-poisoned").unwrap();
            let mut s = e.state.lock();
            s.transport = Some(bridge_arc);
        }

        // Export must fail because connection is poisoned
        let err = match runtime.export_for_transfer("sess-poisoned").await {
            Err(e) => e,
            Ok(_) => panic!(
                "Expected export_for_transfer to fail on poisoned connection, but it succeeded"
            ),
        };
        assert_eq!(err.kind, RemoteFailureKind::Protocol);

        #[cfg(windows)]
        {
            guard1.terminate_and_wait();
            guard2.terminate_and_wait();
        }
    }

    #[tokio::test]
    async fn test_remote_runtime_drop_after_detach_does_not_kill_child() {
        let hub = Arc::new(TerminalOutputHub::default());
        let dialer = Arc::new(NonConnectingDialer {
            calls: AtomicUsize::new(0),
        });
        let runtime = RemoteRuntime::with_connector(hub.clone(), dialer.clone());

        let child1 = spawn_cat_child();
        let child2 = spawn_cat_child();
        #[cfg(windows)]
        let guard1 = OwnedProcessGuard::from_child(&child1, canonical_powershell_path());
        #[cfg(windows)]
        let guard2 = OwnedProcessGuard::from_child(&child2, canonical_powershell_path());

        let pid1 = child1.id().unwrap();
        let pid2 = child2.id().unwrap();
        #[cfg(windows)]
        {
            let _ = (pid1, pid2);
        }

        let ctrl = BridgeConnection::from_child(child1).unwrap();
        let rdr = BridgeConnection::from_child(child2).unwrap();

        let bridge = SshBridgeClient {
            control: Arc::new(tokio::sync::Mutex::new(ctrl)),
            reader: Arc::new(tokio::sync::Mutex::new(rdr)),
            reader_priority: None,
            host_id: "test-host".into(),
            owner_id: "test-owner".into(),
            epoch: Epoch(1),
            handshake: HandshakeResult {
                protocol: PROTOCOL_VERSION,
                capabilities: vec!["sshHelperV1".into()],
                host_id: "test-host".into(),
                owner_id: "test-owner".into(),
                epoch: Epoch(1),
                os: "posix".into(),
                arch: "arm64".into(),
            },
        };

        let d = sample_descriptor("sess-detach", 0);
        let bridge_arc = Arc::new(bridge);
        runtime.insert(d, Some(bridge_arc.clone())).expect("insert");
        {
            let e = runtime.entry("sess-detach").unwrap();
            let mut s = e.state.lock();
            s.transport = Some(bridge_arc);
        }

        // Detach without kill
        runtime
            .detach_without_kill("sess-detach")
            .await
            .expect("detach");

        // Drop runtime
        drop(runtime);

        // Both children must STILL be alive
        #[cfg(unix)]
        {
            assert_eq!(unsafe { libc::kill(pid1 as i32, 0) }, 0);
            assert_eq!(unsafe { libc::kill(pid2 as i32, 0) }, 0);
            unsafe {
                libc::kill(pid1 as i32, libc::SIGKILL);
                libc::kill(pid2 as i32, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            guard1.assert_still_alive();
            guard2.assert_still_alive();
            guard1.terminate_and_wait();
            guard2.terminate_and_wait();
        }
    }

    #[test]
    fn clean_replay_strips_queries_and_remaps_segment_offsets() {
        use crate::terminal::output_hub::{HistoryRange, SessionAttachment};

        // Given: a replay split into two segments where the first segment holds a complete query,
        // so the bytes before the second segment's start shrink. The boundary is a unit boundary,
        // which is what the hub's resize ledger produces - never the middle of a sequence.
        let history = b"prompt \x1b[5nsecond-segment".to_vec();
        let boundary = 7 + b"\x1b[5n".len();
        let ranges = vec![
            HistoryRange {
                cols: Some(80),
                rows: Some(24),
                start: 0,
                end: boundary,
            },
            HistoryRange {
                cols: Some(100),
                rows: Some(30),
                start: boundary,
                end: history.len(),
            },
        ];
        let (tx, receiver) = tokio::sync::broadcast::channel(4);
        drop(tx);
        let mut attachment = SessionAttachment {
            snapshot: crate::terminal::output_hub::AttachmentSnapshot {
                session_id: "remap".into(),
                history_start_sequence: Some(1),
                history_end_sequence: Some(2),
                history,
                history_segments: Vec::new(),
                gap: None,
                history_incomplete: false,
            },
            receiver,
        };

        // When: the replay is cleaned.
        let mapped = clean_replay(&mut attachment, ranges, None);

        // Then: the query is gone and the second segment still starts exactly where its bytes do,
        // so slicing the cleaned history by these offsets yields the original segment text.
        assert!(!attachment
            .snapshot
            .history
            .windows(4)
            .any(|w| w == b"\x1b[5n"));
        let second = &attachment.snapshot.history[mapped[1].start..mapped[1].end];
        assert_eq!(
            second, b"second-segment",
            "offsets point at the wrong bytes"
        );
        assert_eq!(
            &attachment.snapshot.history[mapped[0].start..mapped[0].end],
            b"prompt "
        );
    }

    #[test]
    fn clean_replay_leaves_a_query_free_replay_byte_identical() {
        use crate::terminal::output_hub::{HistoryRange, SessionAttachment};

        let history = b"no queries here\r\n".to_vec();
        let ranges = vec![HistoryRange {
            cols: Some(80),
            rows: Some(24),
            start: 0,
            end: history.len(),
        }];
        let (tx, receiver) = tokio::sync::broadcast::channel(4);
        drop(tx);
        let mut attachment = SessionAttachment {
            snapshot: crate::terminal::output_hub::AttachmentSnapshot {
                session_id: "clean".into(),
                history_start_sequence: Some(1),
                history_end_sequence: Some(1),
                history: history.clone(),
                history_segments: Vec::new(),
                gap: None,
                history_incomplete: false,
            },
            receiver,
        };
        let mapped = clean_replay(&mut attachment, ranges, None);
        assert_eq!(attachment.snapshot.history, history);
        assert_eq!(mapped[0].start, 0);
        assert_eq!(mapped[0].end, history.len());
    }
}
