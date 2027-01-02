//! Typed native machine HTTP. No arbitrary URL/method input or credential projection.

use super::projects;
use crate::remote::machine_protocol as m;
use crate::scoped_contracts::Epoch;
pub use ferryx_paired_host::ClientError;
use reqwest::Method;
use serde::Deserialize;
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationRequest {
    pub host_id: String,
    pub generation: Epoch,
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Operation {
    Capabilities,
    /// Reads this paired host's redacted agent account profiles and quota snapshots
    /// (`GET /api/v1/agent-accounts`).
    AgentAccounts,
    Directories {
        path: Option<String>,
        include_hidden: bool,
    },
    /// Bounded Git repository discovery below a host directory (`repoDiscoveryV1`).
    DiscoverRepos {
        path: Option<String>,
        depth: Option<u8>,
        include_hidden: bool,
    },
    Projects,
    RegisterProject {
        request: m::RegisterRequest,
    },
    UnregisterProject {
        workspace_id: String,
        request: m::UnregisterRequest,
    },
    Worktrees {
        workspace_id: String,
    },
    WorktreeStatus {
        workspace_id: String,
        worktree: m::WorktreeIdentity,
    },
    CreateWorktree {
        request: m::CreateWorktreeRequest,
    },
    DeleteWorktree {
        request: m::DeleteWorktreeRequest,
    },
    Sessions {
        workspace_id: Option<String>,
    },
    Session {
        session_id: String,
        daemon_epoch: Epoch,
    },
    CreateSession {
        request: m::CreateSessionRequest,
    },
    CloseSession {
        session_id: String,
        request: m::CloseSessionRequest,
    },
    /// Asks the host to restore a failed or interrupted pane again (`paneContinuityV1`).
    RestorePane {
        session_id: String,
    },
    Operation {
        request_id: String,
    },
    PasteUploadChunk {
        request: m::PasteUploadChunkRequest,
    },
    /// Reads one byte range of a host file; idempotent, so it is never journaled.
    FileRead {
        request: m::FileReadRequest,
    },
    /// The host's shared layout document for one workspace (`layoutSyncV1`). With
    /// `after_revision` this long-polls until the host's revision is newer. `worktree_key`
    /// selects one worktree bucket of that workspace.
    LayoutGet {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<u64>,
    },
    /// Publishes a layout document. Never journaled: a stale base is answered with the host's
    /// stored document, so a retry cannot double-apply.
    LayoutPut {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_key: Option<String>,
        base_revision: u64,
        tabs: Vec<m::SharedTab>,
    },
    /// The host's view document for one workspace (`workspaceViewV1`): worktree order and pane
    /// marks. With `after_revision` this long-polls until the host's revision differs.
    ViewGet {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<u64>,
    },
    /// Writes worktree order and reads. Never journaled: a stale base is answered with the
    /// host's stored document.
    ViewPut {
        workspace_id: String,
        base_revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_order: Option<Vec<String>>,
        #[serde(default)]
        read: Vec<m::PaneMarkRead>,
    },
    /// Writes one byte range of a host file. Offset writes are idempotent and are not journaled.
    FileWrite {
        request: m::FileWriteRequest,
    },
    /// One page of a directory. Idempotent and never journaled.
    FileList {
        request: m::FileListRequest,
    },
    /// Creates one directory. Idempotent and never journaled.
    FileMkdir {
        request: m::FileMkdirRequest,
    },
    /// Capability probe for DAG streaming. The stream itself is a socket, opened by
    /// [`MachineClient::attach_dag`], not an HTTP result.
    DagStream {
        workspace_id: String,
    },
    /// Capability probe for the forwarded RPC socket (`socket_forward_v1`). Like
    /// [`Self::DagStream`] the stream itself is a socket, opened by
    /// [`MachineClient::attach_socket_forward`], so the probe only reads the capability list.
    SocketForward,
    /// Capability probe for non-interactive command execution (`execV1`). The stream itself is
    /// opened by [`MachineClient::attach_exec`].
    Exec,
    /// Spawns a detached server-managed remote command job (`execJobsV1`); non-idempotent.
    ExecJobStart {
        request: crate::remote::exec_api::ExecJobStartRequest,
    },
    /// Polls status, exit code, elapsed time, and output byte cursor of a detached job (`execJobsV1`).
    ExecJobStatus {
        job_id: String,
    },
    /// Reads incremental stdout/stderr output from a detached job's ring buffer (`execJobsV1`).
    ExecJobOutput {
        job_id: String,
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// Delivers a signal (`INT`/`TERM`/`KILL`) to a running detached job (`execJobsV1`).
    ExecJobSignal {
        job_id: String,
        signal: String,
    },
    /// Terminates (if running) and reclaims a detached job (`execJobsV1`).
    ExecJobDelete {
        job_id: String,
    },
    /// Capability probe for generic TCP port forwarding (`tcp_forward_v1`). The stream itself
    /// is opened by [`MachineClient::attach_tcp_forward`].
    TcpForward,
    /// Capability probe for the built-in SSH server (`ssh_v1`). The stream itself is opened by
    /// [`MachineClient::attach_ssh`].
    Ssh,
    /// Agent control on the paired host. Send/Answer/Stop are mutations and are not retried.
    /// `fence` marks a supervisor's input: it rides the send/answer/stop body and the host
    /// refuses it when stale (`STALE_SUPERVISOR_FENCE`). A person's control carries none.
    AgentControl {
        op: ferryx_agent_control_proto::AgentControlOp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
    },
    /// Host and per-session resource sample (`resourceUsageV1`); read-only.
    Resources,
    /// Host or session process list (`resourceProcessesV1`, E2E-only); read-only.
    ResourceProcesses {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// Force-terminate one process by PID (`resourceProcessesV1`, E2E-only); non-idempotent mutation.
    KillProcess {
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<u64>,
    },
    /// The browser tabs the paired host shares (`browserRemoteV1`); read-only.
    BrowserSessions,
    /// Opens a headless browser tab on the paired host (`browserHeadlessV1`).
    BrowserOpen {
        url: String,
    },
    /// Closes a headless browser tab on the paired host (`browserHeadlessV1`).
    BrowserClose {
        browser_id: String,
    },
    /// Reads the paired host's headless browser engine install status (`browserHeadlessV1`).
    BrowserEngineStatus,
    /// Starts installing the paired host's headless browser engine (`browserHeadlessV1`).
    BrowserEngineInstall,
    /// Opens `/api/v1/browser/agent` on the paired host (`browserAgentV1`).
    BrowserAgent,
    /// One browser command on the paired host (`browserRemoteV1`). The host's browser backend
    /// validates it exactly as it validates a remote UI client: a closed command whitelist,
    /// `eval` refused because a forwarded operation never carries an approval, and every
    /// mutation gated behind `Execute` with a driver lease.
    Browser {
        browser_id: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
        /// The driver lease the caller holds (claimed with `command: "driverClaim"`); the host
        /// refuses a mutation without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_epoch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_instance_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop_epoch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        document_generation: Option<String>,
    },
    /// A new supervisor lease holder raises the host's fence for its account
    /// (`POST supervisor/fence`, `supervisorFenceV1`). `supervisor_id` names a bot other than
    /// `default` and is sent only to a `supervisorBotsV1` host; an older host is refused
    /// `SUPERVISOR_PEER_TOO_OLD` before anything is sent.
    SupervisorFence {
        account: String,
        fence: u64,
        #[serde(
            default,
            deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id",
            skip_serializing_if = "Option::is_none"
        )]
        supervisor_id: Option<String>,
    },
    /// One supervisor request envelope for the machine holding the supervisor lease
    /// (`POST supervisor/request`), sent by a standby on behalf of its owner's CLI or MCP.
    SupervisorRequest {
        envelope: serde_json::Value,
    },
    /// A standby's observation of its own panes (keystrokes, a relayed input, a worker
    /// report) for the holder that supervises them (`POST supervisor/observe`).
    SupervisorObserve {
        observation: serde_json::Value,
    },
    /// A standby desktop's lane-lifecycle operation forwarded to the supervisor lease holder
    /// (`POST supervisor/lane-lifecycle`).
    LaneLifecycle {
        operation: String,
        body: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_id: Option<String>,
    },
    /// A standby desktop's read of the holder's supervisor (`POST supervisor/peer/read`,
    /// `supervisorPeerV1`): the snapshot, panel, PR lane, conversation, memory or transcript.
    /// End-to-end only, like the other two peer operations.
    SupervisorRead {
        request: crate::daemon::protocol::SupervisorReadAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_id: Option<String>,
    },
    /// One owner message from a standby desktop's composer for the holder's supervisor
    /// (`POST supervisor/peer/converse`): `{text, mentions, requestId, questionId}`.
    SupervisorConverse {
        input: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_id: Option<String>,
    },
    /// One panel control from a standby desktop run on the holder
    /// (`POST supervisor/peer/control`): a tagged `action` such as `setPaused` or `handOver`.
    SupervisorControl {
        action: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_id: Option<String>,
    },
    /// One supervisor chat op from a standby for the holder's hub
    /// (`POST supervisor/peer/chat`, `supervisorChatPeerV1`, end-to-end only): a tagged
    /// `ferryx_hub::supervisor_chat::ops::ChatOp`.
    SupervisorPeerChat {
        op: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_id: Option<String>,
    },
    /// One synced-memory exchange round (`POST supervisor/peer/memory-sync`,
    /// `supervisorMemorySyncV1`, end-to-end only): a `ferryx_hub::sync::MemoryExchangeRequest`.
    SupervisorPeerMemorySync {
        exchange: serde_json::Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationResponse {
    pub host_id: String,
    pub generation: Epoch,
    pub result: OperationResult,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
pub enum OperationResult {
    Capabilities(m::Capabilities),
    AgentAccounts(serde_json::Value),
    Directories(m::Directories),
    DiscoverRepos(DiscoveredRepos),
    Projects(projects::Projects),
    RegisterProject(projects::Project),
    UnregisterProject(()),
    Worktrees(m::Worktrees),
    WorktreeStatus(m::WorktreeStatus),
    CreateWorktree(m::Worktree),
    DeleteWorktree(()),
    Sessions(m::Sessions),
    Session(m::SessionDetail),
    CreateSession(m::Session),
    CloseSession(()),
    RestorePane(()),
    Operation(m::Operation),
    PasteUploadChunk(m::PasteUploadChunkResult),
    FileRead(m::FileReadResult),
    FileWrite(m::FileWriteResult),
    FileList(m::FileListResult),
    FileMkdir(m::FileMkdirResult),
    /// The host's stored layout document (also the answer to a stale-base write).
    Layout(m::SharedLayout),
    /// A layout write whose base revision the host had already moved past.
    LayoutConflict(m::SharedLayout),
    /// The host's stored view document.
    View(m::WorkspaceView),
    /// A view write the host refused; the document is the one it kept.
    ViewConflict(m::WorkspaceView),
    AgentControl(serde_json::Value),
    /// The paired host's answer to a browser command, tab listing or tab open.
    Browser(serde_json::Value),
    Resources(crate::daemon::resource_usage::HostResourceSnapshot),
    ResourceProcesses(crate::daemon::resource_usage::ProcessListSnapshot),
    KillProcess(()),
    /// The holder's answer to a supervisor request or observation.
    Supervisor(serde_json::Value),
    ExecJobStart(crate::remote::exec_api::ExecJobSummary),
    ExecJobStatus(crate::remote::exec_api::ExecJobSummary),
    ExecJobOutput(crate::remote::exec_api::ExecJobOutputResponse),
    ExecJobSignal(crate::remote::exec_api::ExecJobSignalResponse),
    ExecJobDelete(crate::remote::exec_api::ExecJobDeleteResponse),
}

/// Desktop projection of [m::Repositories]: a registered row carries the desktop
/// workspace id (`daemon:<sha256>`) next to the host's own id, so the caller can open
/// the existing project without a second inventory read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredRepos {
    pub path: String,
    pub repos: Vec<DiscoveredRepo>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredRepo {
    pub repo_root: String,
    pub is_linked_worktree: bool,
    pub git_common_dir: Option<String>,
    pub branch: Option<String>,
    /// Desktop workspace id of the registered project, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_workspace_id: Option<String>,
    /// The host's own workspace id for the same registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_workspace_id: Option<String>,
    pub target: crate::scoped_contracts::RunTarget,
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// A supervisor chat turn over the holder's body limit, refused before anything is sent: a code of
/// its own, because `PAYLOAD_TOO_LARGE` is also an answer too large to read.
pub const CHAT_TURN_TOO_LARGE: &str = "CHAT_TURN_TOO_LARGE";

pub struct Route {
    pub method: Method,
    pub segments: Vec<String>,
    pub query: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub capability: Option<&'static str>,
    /// `agentControlConversationGuardV1` when `expected_conversation_id` is supplied on
    /// `Send`/`Deliver`/`ScheduledSend`: older paired hosts without it fail closed with
    /// `CAPABILITY_UNSUPPORTED` before anything is sent.
    pub conversation_guard_capability: Option<&'static str>,
    /// `supervisorBotsV1` when the body names a supervisor bot other than `default`: a host
    /// without it is refused `SUPERVISOR_PEER_TOO_OLD` before anything is sent (D21).
    pub bots_capability: Option<&'static str>,
    /// Bot id to serialize on `"supervisorId"` when the peer advertises `supervisorBotsV1` (D20),
    /// or strip when the peer lacks it.
    pub bot_wire_id: Option<String>,
    pub request_id: Option<String>,
    pub response_limit: usize,
    /// Largest body the host's route takes, and the code a larger one is refused with here.
    pub request_limit: usize,
    pub too_large: &'static str,
    /// Safe to resend over the relay after a direct transport loss.
    pub idempotent: bool,
    /// Overrides the default HTTP budget. `wait` needs up to five minutes.
    pub budget_secs: Option<u64>,
    /// A 409 answer is this route's domain result, not a failure (layout compare-and-set).
    pub conflict_is_answer: bool,
    /// Set by the transport when the host answered the conflict status this route accepts, so
    /// the decoder can tell an accepted write from a stale-base answer carrying the same shape.
    pub saw_conflict: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Carried only inside the host's end-to-end encrypted session: a lease without the machine
    /// attach key is refused (`REPAIR_REQUIRED`) before anything is sent, never downgraded to
    /// plaintext or a direct origin.
    pub e2e_only: bool,
    /// Carried by a relay session of its own, never by a session that took a direct path, for a
    /// route the host serves only to relayed devices.
    pub relay_only: bool,
    /// The remote desktop share this request uses, sent in the share header. A share is served
    /// only to relayed devices, so `relay_only` is set with it.
    pub rd_share: Option<String>,
    /// Content type of the request body and of a successful answer.
    pub media_type: &'static str,
}

impl Route {
    /// Refuses a body the host's route would not take, before anything is sent.
    pub fn check_body(&self) -> Result<()> {
        match &self.body {
            Some(body) if body.len() > self.request_limit => {
                Err(ClientError::local(self.too_large))
            }
            _ => Ok(()),
        }
    }

    /// Enforces that a paired host advertises [`AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY`]
    /// whenever this route carries an `expected_conversation_id` precondition.
    /// Older hosts without the capability fail closed with `CAPABILITY_UNSUPPORTED`.
    pub fn check_conversation_guard_capability(&self, capabilities: &[String]) -> Result<()> {
        if let Some(required) = self.conversation_guard_capability {
            if !ferryx_agent_control_proto::capability_advertised(capabilities, required) {
                return Err(ClientError::local(
                    ferryx_agent_control_proto::CAPABILITY_UNSUPPORTED_CODE,
                ));
            }
        }
        Ok(())
    }

    /// The HTTP budget of one attempt, and the whole budget of a direct attempt plus its relay
    /// retry. Read-only machine operations ride the relay tunnel, whose round trips can
    /// legitimately exceed 10s under tunnel churn; the mutation budget is larger because remote
    /// git/filesystem calls on enterprise repos can take tens of seconds. `wait` overrides it:
    /// its caller timeout is clamped to five minutes.
    pub fn budget(&self) -> Duration {
        Duration::from_secs(
            self.budget_secs
                .unwrap_or(if self.body.is_some() { 60 } else { 45 }),
        )
    }
}

impl Operation {
    pub fn is_mutation(&self) -> bool {
        if let Self::AgentControl { op, .. } = self {
            return op.is_input_mutation();
        }
        matches!(
            self,
            Self::RegisterProject { .. }
                | Self::UnregisterProject { .. }
                | Self::LayoutPut { .. }
                | Self::ViewPut { .. }
                | Self::CreateWorktree { .. }
                | Self::DeleteWorktree { .. }
                | Self::CreateSession { .. }
                | Self::CloseSession { .. }
                | Self::RestorePane { .. }
                | Self::KillProcess { .. }
                | Self::ExecJobStart { .. }
                | Self::ExecJobSignal { .. }
                | Self::ExecJobDelete { .. }
                | Self::SupervisorRequest { .. }
                | Self::SupervisorObserve { .. }
                | Self::LaneLifecycle { .. }
                | Self::SupervisorConverse { .. }
                | Self::SupervisorControl { .. }
                | Self::SupervisorPeerChat { .. }
                | Self::SupervisorPeerMemorySync { .. }
        )
    }

    /// The caller-supplied id of an agent-control mutation, when it has one.
    ///
    /// This is not a workspace-journal id: agent control must not enter that journal, because a
    /// pending record there becomes an `OutcomeUnknown` workspace operation on restart.
    pub fn agent_control_mutation_id(&self) -> Option<String> {
        match self {
            Self::AgentControl { op, .. } if op.is_input_mutation() => op.mutation_request_id(),
            _ => None,
        }
    }

    pub fn route(&self) -> Result<Route> {
        let mut r = Route {
            method: Method::GET,
            segments: vec![],
            query: vec![],
            body: None,
            capability: None,
            conversation_guard_capability: None,
            bots_capability: None,
            bot_wire_id: None,
            request_id: None,
            response_limit: m::MACHINE_JSON_MAX_BYTES,
            request_limit: m::MACHINE_JSON_MAX_BYTES,
            too_large: "PAYLOAD_TOO_LARGE",
            idempotent: true,
            budget_secs: None,
            conflict_is_answer: false,
            saw_conflict: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            e2e_only: false,
            relay_only: false,
            rd_share: None,
            media_type: "application/json",
        };
        let close_path;
        let mut path;
        match self {
            Self::Capabilities => {
                path = "capabilities";
            }
            Self::AgentAccounts => {
                path = "agent-accounts";
            }
            Self::Resources => {
                path = "resources";
                r.capability = Some(crate::remote::resources_api::RESOURCE_USAGE_CAPABILITY);
                r.response_limit = m::RESOURCES_JSON_MAX_BYTES;
            }
            Self::BrowserSessions => {
                path = "browser/sessions";
                r.capability = Some(crate::remote::server::BROWSER_REMOTE_CAPABILITY);
            }
            Self::BrowserOpen { url } => {
                path = "browser/sessions";
                r.method = Method::POST;
                r.capability =
                    Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY);
                // A replay would open a second tab.
                r.idempotent = false;
                r.body = Some(
                    serde_json::to_vec(&serde_json::json!({ "url": url }))
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::BrowserClose { browser_id } => {
                if !crate::remote::server::valid_socket_target(&format!(
                    "/api/v1/browser/{browser_id}"
                )) {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                close_path = format!("browser/sessions/{browser_id}");
                path = &close_path;
                r.method = Method::DELETE;
                r.capability =
                    Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY);
            }
            Self::BrowserEngineStatus => {
                path = "browser/engine";
                r.method = Method::GET;
                r.capability =
                    Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY);
            }
            Self::BrowserEngineInstall => {
                path = "browser/engine/install";
                r.method = Method::POST;
                r.capability =
                    Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY);
                r.idempotent = false;
            }
            Self::ResourceProcesses { session_id } => {
                path = "resources/processes";
                r.capability = Some(crate::remote::resources_api::RESOURCE_PROCESSES_CAPABILITY);
                r.e2e_only = true;
                r.response_limit = m::PROCESS_LIST_JSON_MAX_BYTES;
                if let Some(sid) = session_id {
                    if sid.is_empty() || sid.len() > 128 || sid.chars().any(char::is_control) {
                        return Err(ClientError::local("INVALID_REQUEST"));
                    }
                    r.query.push(("sessionId".into(), sid.clone()));
                }
            }
            Self::KillProcess { pid, started_at } => {
                if *pid == 0 || *pid > i32::MAX as u32 {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                path = "resources/processes/kill";
                r.method = Method::POST;
                r.capability = Some(crate::remote::resources_api::RESOURCE_PROCESSES_CAPABILITY);
                r.e2e_only = true;
                let mut body = serde_json::json!({ "pid": pid });
                if let Some(ts) = started_at {
                    body["startedAt"] = serde_json::json!(ts);
                }
                r.body = Some(
                    serde_json::to_vec(&body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::Browser {
                browser_id,
                command,
                params,
                lease_epoch,
                device_id,
                connection_id,
                browser_instance_id,
                desktop_epoch,
                document_generation,
            } => {
                path = "browser/command";
                r.method = Method::POST;
                r.capability = Some(crate::remote::server::BROWSER_REMOTE_CAPABILITY);
                // A command that changes the page is a mutation: it must not be retried when
                // the answer is ambiguous, or the host would apply it twice.
                r.idempotent = matches!(command.as_str(), "getState" | "snapshot");
                r.body = Some(
                    serde_json::to_vec(&serde_json::json!({
                        "browserId": browser_id,
                        "command": command,
                        "params": params,
                        "leaseEpoch": lease_epoch,
                        "deviceId": device_id,
                        "connectionId": connection_id,
                        "browserInstanceId": browser_instance_id,
                        "desktopEpoch": desktop_epoch,
                        "documentGeneration": document_generation,
                    }))
                    .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::SupervisorRequest { .. } => {
                path = "supervisor/request";
                r.capability = Some(crate::remote::server::supervisor_api::SUPERVISOR_CAPABILITY);
            }
            Self::SupervisorObserve { .. } => {
                path = "supervisor/observe";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_OBSERVE_CAPABILITY);
            }
            Self::LaneLifecycle { .. } => {
                path = "supervisor/lane-lifecycle";
                r.capability = Some(
                    crate::remote::server::supervisor_api::SUPERVISOR_LANE_LIFECYCLE_CAPABILITY,
                );
                // Full lifecycle models (all sections + archived rows) and `identities` listings
                // can exceed the 64 KiB machine JSON default with deep/UTF-8 paths or large fleets.
                r.request_limit = m::SUPERVISOR_READ_JSON_MAX_BYTES;
                r.response_limit = m::SUPERVISOR_READ_JSON_MAX_BYTES;
            }
            Self::SupervisorRead { .. } => {
                path = "supervisor/peer/read";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_PEER_CAPABILITY);
                r.e2e_only = true;
                r.response_limit = m::SUPERVISOR_READ_JSON_MAX_BYTES;
            }
            Self::SupervisorConverse { .. } => {
                path = "supervisor/peer/converse";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_PEER_CAPABILITY);
                r.e2e_only = true;
                // The holder answers once the supervisor's turn ends, as the desktop's own
                // converse does.
                r.budget_secs = Some(300);
            }
            Self::SupervisorControl { .. } => {
                path = "supervisor/peer/control";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_PEER_CAPABILITY);
                r.e2e_only = true;
            }
            Self::SupervisorPeerChat { .. } => {
                path = "supervisor/peer/chat";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_CHAT_PEER_CAPABILITY);
                r.e2e_only = true;
                // A send runs the holder's harness turn (up to 600 s) before it answers.
                r.budget_secs = Some(660);
                // A turn carries its images inline.
                r.request_limit = ferryx_hub_proto::supervisor_chat::SEND_TURN_BODY_MAX;
                r.too_large = CHAT_TURN_TOO_LARGE;
                // A sent turn answers with up to 8 recalled memories of up to
                // `MEMORY_CONTENT_MAX_BYTES` each beside the reply and its user turn, past the
                // 64 KiB machine JSON default; the supervisor read cap holds several times that.
                r.response_limit = m::SUPERVISOR_READ_JSON_MAX_BYTES;
            }
            Self::SupervisorPeerMemorySync { .. } => {
                path = "supervisor/peer/memory-sync";
                r.capability =
                    Some(crate::remote::server::supervisor_api::SUPERVISOR_MEMORY_SYNC_CAPABILITY);
                r.e2e_only = true;
                // Each direction carries one exchange page (`EXCHANGE_PAGE_BYTES`) plus its
                // envelope: the bound the holder's route takes its body with.
                r.request_limit = ferryx_hub_proto::sync::EXCHANGE_BODY_MAX;
                r.response_limit = ferryx_hub_proto::sync::EXCHANGE_BODY_MAX;
            }
            Self::Directories {
                path: p,
                include_hidden,
            } => {
                path = "fs/directories";
                r.capability = Some("directoryBrowseV1");
                if let Some(p) = p {
                    r.query.push(("path".into(), p.clone()));
                }
                r.query
                    .push(("includeHidden".into(), include_hidden.to_string()));
            }
            Self::DiscoverRepos {
                path: p,
                depth,
                include_hidden,
            } => {
                path = "fs/repositories";
                r.capability = Some(crate::remote::repo_discovery::REPO_DISCOVERY_CAPABILITY);
                r.response_limit = m::DIRECTORY_JSON_MAX_BYTES;
                if let Some(p) = p {
                    r.query.push(("path".into(), p.clone()));
                }
                if let Some(depth) = depth {
                    if !(1..=crate::remote::repo_discovery::MAX_DEPTH).contains(depth) {
                        return Err(ClientError::local("INVALID_REQUEST"));
                    }
                    r.query.push(("depth".into(), depth.to_string()));
                }
                r.query
                    .push(("includeHidden".into(), include_hidden.to_string()));
            }
            Self::Projects | Self::RegisterProject { .. } | Self::UnregisterProject { .. } => {
                path = "workspace/projects";
                r.capability = Some("machineWorkspaceV1");
            }
            Self::WorktreeStatus {
                workspace_id,
                worktree,
            } => {
                path = "workspace/worktrees/status";
                r.capability = Some("managedWorktreesV1");
                r.query.extend([
                    ("workspaceId".into(), workspace_id.clone()),
                    ("wsId".into(), worktree.ws_id.clone()),
                    ("slug".into(), worktree.slug.clone()),
                ]);
            }
            Self::Worktrees { workspace_id } => {
                path = "workspace/worktrees";
                r.capability = Some("managedWorktreesV1");
                r.query.push(("workspaceId".into(), workspace_id.clone()));
            }
            Self::CreateWorktree { .. } | Self::DeleteWorktree { .. } => {
                path = "workspace/worktrees";
                r.capability = Some("managedWorktreesV1");
            }
            Self::Sessions { workspace_id } => {
                path = "sessions";
                r.capability = Some("terminalCreateV1");
                if let Some(id) = workspace_id {
                    r.query.push(("workspaceId".into(), id.clone()));
                }
            }
            Self::Session { daemon_epoch, .. } => {
                path = "sessions";
                r.capability = Some("terminalCreateV1");
                r.query
                    .push(("daemonEpoch".into(), daemon_epoch.0.to_string()));
            }
            Self::CloseSession { .. } => {
                path = "sessions";
                r.capability = Some("terminalCreateV1");
            }
            Self::RestorePane { .. } => {
                path = "sessions";
                r.capability = Some(crate::daemon::protocol::PANE_CONTINUITY_CAPABILITY);
            }
            Self::CreateSession { request } => {
                path = "sessions";
                r.capability = Some(match request.startup {
                    // A host that reads this key serves every startup below.
                    _ if request.opener.is_some() => m::SESSION_OPENER_CAPABILITY,
                    m::Startup::AgentContinue { .. } => {
                        crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY
                    }
                    m::Startup::AgentLaunch { .. } => m::SESSION_AGENT_LAUNCH_CAPABILITY,
                    // An older host would refuse the unknown key; ask it only of a host that
                    // reads it, and never drop the user's shell silently.
                    _ if request.shell.is_some() => m::SHELL_PREFERENCE_CAPABILITY,
                    _ => "terminalCreateV1",
                });
            }
            Self::Operation { .. } => {
                path = "workspace/operations";
                r.capability = Some("machineWorkspaceV1");
            }
            Self::PasteUploadChunk { .. } => {
                path = "workspace/paste-upload";
                r.capability = Some("machineWorkspaceV1");
            }
            Self::FileRead { .. } => {
                path = "workspace/file-read";
                r.capability = Some(super::file_read::PAIRED_FILE_READ_CAPABILITY);
                r.response_limit = m::FILE_READ_JSON_MAX_BYTES;
            }
            Self::FileWrite { .. } => {
                path = "workspace/file-write";
                r.capability = Some(super::file_write::PAIRED_FILE_WRITE_CAPABILITY);
            }
            Self::FileList { .. } => {
                path = "workspace/file-list";
                r.capability = Some(super::file_tree::PAIRED_FILE_LIST_CAPABILITY);
            }
            Self::FileMkdir { .. } => {
                path = "workspace/file-mkdir";
                r.capability = Some(super::file_tree::PAIRED_FILE_MKDIR_CAPABILITY);
            }
            Self::LayoutGet {
                workspace_id,
                worktree_key,
                after_revision,
            } => {
                path = "workspace/layout";
                r.capability = Some(m::LAYOUT_SYNC_CAPABILITY);
                r.query.push(("workspaceId".into(), workspace_id.clone()));
                if let Some(key) = worktree_key {
                    r.query.push(("worktreeKey".into(), key.clone()));
                }
                if let Some(revision) = after_revision {
                    r.query.push(("afterRevision".into(), revision.to_string()));
                    // The host parks up to 25 s before it answers; outlast that park.
                    r.budget_secs = Some(40);
                }
            }
            // The workspace id travels in the PUT body (`workspaceId`), and the answer's
            // document is checked against it in `map_result`, so the route needs no query.
            Self::LayoutPut { .. } => {
                path = "workspace/layout";
                r.capability = Some(m::LAYOUT_SYNC_CAPABILITY);
            }
            Self::ViewGet {
                workspace_id,
                after_revision,
            } => {
                path = "workspace/view";
                r.capability = Some(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY);
                r.query.push(("workspaceId".into(), workspace_id.clone()));
                if let Some(revision) = after_revision {
                    r.query.push(("afterRevision".into(), revision.to_string()));
                    // The host parks up to 25 s before it answers; outlast that park.
                    r.budget_secs = Some(40);
                }
            }
            Self::ViewPut { .. } => {
                path = "workspace/view";
                r.capability = Some(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY);
            }
            Self::DagStream { .. } => {
                path = "capabilities";
                r.capability = Some(crate::remote::dag_api::DAG_STREAM_CAPABILITY);
            }
            Self::SocketForward => {
                path = "capabilities";
                r.capability = Some(crate::remote::cloud_socket::SOCKET_FORWARD_CAPABILITY);
            }
            Self::Exec => {
                path = "capabilities";
                r.capability = Some(crate::remote::exec_api::EXEC_CAPABILITY);
            }
            Self::ExecJobStart { request } => {
                path = "exec/jobs";
                r.method = Method::POST;
                r.capability = Some(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
                r.idempotent = false;
                r.body = Some(
                    serde_json::to_vec(request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::ExecJobStatus { job_id } => {
                if !crate::remote::exec_api::valid_exec_job_id(job_id) {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                close_path = format!("exec/jobs/{job_id}");
                path = &close_path;
                r.capability = Some(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
            }
            Self::ExecJobOutput {
                job_id,
                offset,
                limit,
            } => {
                if !crate::remote::exec_api::valid_exec_job_id(job_id) {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                close_path = format!("exec/jobs/{job_id}/output");
                path = &close_path;
                r.capability = Some(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
                r.response_limit = crate::remote::exec_api::EXEC_JOB_OUTPUT_JSON_MAX_BYTES;
                r.query.push(("offset".into(), offset.to_string()));
                if let Some(limit) = limit {
                    r.query.push(("limit".into(), limit.to_string()));
                }
            }
            Self::ExecJobSignal { job_id, signal } => {
                if !crate::remote::exec_api::valid_exec_job_id(job_id) {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                close_path = format!("exec/jobs/{job_id}/signal");
                path = &close_path;
                r.method = Method::POST;
                r.capability = Some(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
                r.idempotent = false;
                r.body = Some(
                    serde_json::to_vec(&crate::remote::exec_api::ExecJobSignalRequest {
                        signal: signal.clone(),
                    })
                    .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::ExecJobDelete { job_id } => {
                if !crate::remote::exec_api::valid_exec_job_id(job_id) {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                close_path = format!("exec/jobs/{job_id}");
                path = &close_path;
                r.method = Method::DELETE;
                r.capability = Some(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
            }
            Self::TcpForward => {
                path = "capabilities";
                r.capability = Some(crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY);
            }
            Self::Ssh => {
                path = "capabilities";
                r.capability = Some(crate::remote::ssh_server::SSH_CAPABILITY);
            }
            Self::BrowserAgent => {
                path = "capabilities";
                r.capability = Some(crate::remote::server::BROWSER_AGENT_CAPABILITY);
            }
            Self::SupervisorFence { supervisor_id, .. } => {
                path = "supervisor/fence";
                r.capability = Some(ferryx_agent_control_proto::fence::SUPERVISOR_FENCE_CAPABILITY);
                if supervisor_id.is_some() {
                    r.bots_capability =
                        Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                }
            }
            Self::AgentControl { op, .. } => {
                path = "agent-control/sessions";
                r.capability = Some(ferryx_agent_control_proto::AGENT_CONTROL_REMOTE_CAPABILITY);
                match op {
                    ferryx_agent_control_proto::AgentControlOp::List => {}
                    // Placement's resource read is answered by the host's resources route,
                    // which every host with `resourceUsageV1` serves.
                    ferryx_agent_control_proto::AgentControlOp::HostResources(_) => {
                        path = "resources";
                        r.capability =
                            Some(crate::remote::resources_api::RESOURCE_USAGE_CAPABILITY);
                        r.response_limit = m::RESOURCES_JSON_MAX_BYTES;
                    }
                    ferryx_agent_control_proto::AgentControlOp::Read { session_id }
                    | ferryx_agent_control_proto::AgentControlOp::Send { session_id, .. }
                    | ferryx_agent_control_proto::AgentControlOp::Deliver { session_id, .. }
                    | ferryx_agent_control_proto::AgentControlOp::Answer { session_id, .. }
                    | ferryx_agent_control_proto::AgentControlOp::Stop { session_id, .. }
                    | ferryx_agent_control_proto::AgentControlOp::Wait { session_id, .. }
                    | ferryx_agent_control_proto::AgentControlOp::Acknowledge {
                        session_id, ..
                    } => {
                        if !crate::agent_transcript::is_valid_session_id(session_id) {
                            return Err(ClientError::local("INVALID_REQUEST"));
                        }
                    }
                    ferryx_agent_control_proto::AgentControlOp::WaitMulti {
                        session_ids,
                        until,
                        timeout_ms,
                        ..
                    } => {
                        if session_ids.is_empty()
                            || session_ids
                                .iter()
                                .any(|sid| !crate::agent_transcript::is_valid_session_id(sid))
                            || !ferryx_agent_control_proto::events::until_is_known(until)
                            || *timeout_ms == 0
                        {
                            return Err(ClientError::local("INVALID_REQUEST"));
                        }
                        path = "agent-control/wait-multi";
                        r.method = Method::POST;
                        r.idempotent = true;
                        r.capability =
                            Some(ferryx_agent_control_proto::AGENT_CONTROL_WAIT_MULTI_CAPABILITY);
                        let timeout_ms = (*timeout_ms)
                            .min(ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS);
                        r.budget_secs = Some(timeout_ms.div_ceil(1000).saturating_add(15).min(315));
                    }
                    ferryx_agent_control_proto::AgentControlOp::Events { instance, after } => {
                        path = "agent-control/events";
                        r.capability =
                            Some(ferryx_agent_control_proto::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
                        r.query.push(("after".into(), after.to_string()));
                        if let Some(instance) = instance {
                            r.query.push(("instance".into(), instance.clone()));
                        }
                    }
                    ferryx_agent_control_proto::AgentControlOp::TurnResult { request_id } => {
                        if request_id.trim().is_empty() {
                            return Err(ClientError::local("INVALID_REQUEST"));
                        }
                        path = "agent-control/turn-result";
                        // A host without turn results is never asked for one.
                        r.capability =
                            Some(ferryx_agent_control_proto::AGENT_CONTROL_TURN_RESULT_CAPABILITY);
                        r.query.push(("requestId".into(), request_id.clone()));
                    }
                    ferryx_agent_control_proto::AgentControlOp::Spawn {
                        parent_session_id,
                        profile,
                        ..
                    } => {
                        if profile.is_some() {
                            return Err(ClientError::local(
                                ferryx_agent_control_proto::LAUNCH_PROFILE_REMOTE_REFUSED_CODE,
                            ));
                        }
                        if parent_session_id.as_deref().is_some_and(|parent| {
                            !crate::agent_transcript::is_valid_session_id(parent)
                        }) {
                            return Err(ClientError::local("INVALID_REQUEST"));
                        }
                        path = "agent-control/spawn";
                        // A host that cannot spawn is never sent one.
                        r.capability =
                            Some(ferryx_agent_control_proto::AGENT_CONTROL_SPAWN_CAPABILITY);
                    }
                    ferryx_agent_control_proto::AgentControlOp::Ask(_)
                    | ferryx_agent_control_proto::AgentControlOp::InboxAnswer(_)
                    | ferryx_agent_control_proto::AgentControlOp::InboxCancel(_)
                    | ferryx_agent_control_proto::AgentControlOp::Triage(_)
                    | ferryx_agent_control_proto::AgentControlOp::ScheduledSend(_)
                    | ferryx_agent_control_proto::AgentControlOp::ClearUnknownDraft(_) => {
                        if op.team_session_id().is_some_and(|session_id| {
                            !crate::agent_transcript::is_valid_session_id(session_id)
                        }) {
                            return Err(ClientError::local("INVALID_REQUEST"));
                        }
                        // Every op of this arm carries a team-machine op; a host that does not
                        // advertise its capability is never sent it.
                        if let Some(team) = op.team_machine_op() {
                            path = team_machine_route(team);
                            r.capability = Some(team.capability());
                            r.method = Method::POST;
                        }
                    }
                }
                // A delivery rides the send route with `observeMs`, but only to a host that
                // reports causal start receipts; any other host is never sent it. Its budget
                // covers the host's readiness wait, its submit deadline and the start wait.
                // An older host without conversation-guard support fails closed with
                // CAPABILITY_UNSUPPORTED when expected_conversation_id is supplied.
                if op.expected_conversation_id().is_some() {
                    r.conversation_guard_capability = Some(
                        ferryx_agent_control_proto::AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY,
                    );
                }
                // An older host without the read store is never sent an acknowledgement.
                if matches!(
                    op,
                    ferryx_agent_control_proto::AgentControlOp::Acknowledge { .. }
                ) {
                    r.capability = Some(ferryx_agent_control_proto::required_capability(op, None));
                    r.method = Method::POST;
                }
                if let ferryx_agent_control_proto::AgentControlOp::Deliver { observe_ms, .. } = op {
                    r.capability =
                        Some(ferryx_agent_control_proto::AGENT_CONTROL_RECEIPTS_CAPABILITY);
                    let observe =
                        ferryx_agent_control_proto::delivery::observe_deadline(*observe_ms);
                    let submit = crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS;
                    r.budget_secs = Some(
                        submit
                            .div_ceil(1000)
                            .saturating_add(
                                ferryx_agent_control_proto::delivery::PANE_READY_WAIT.as_secs(),
                            )
                            .saturating_add(observe.as_secs())
                            .saturating_add(15)
                            .min(315),
                    );
                }
                if let ferryx_agent_control_proto::AgentControlOp::Wait {
                    until,
                    instance,
                    after_revision,
                    after,
                    timeout_ms,
                    ..
                } = op
                {
                    if !ferryx_agent_control_proto::events::until_is_known(until)
                        || *timeout_ms == 0
                    {
                        return Err(ClientError::local("INVALID_REQUEST"));
                    }
                    r.capability =
                        Some(ferryx_agent_control_proto::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
                    let timeout_ms = (*timeout_ms)
                        .min(ferryx_agent_control_proto::policy::AGENT_CONTROL_TIMEOUT_MAX_MS);
                    r.query.push(("until".into(), until.clone()));
                    if let Some(instance) = instance {
                        r.query.push(("instance".into(), instance.clone()));
                    }
                    r.query.push(("after".into(), after.to_string()));
                    r.query.push(("timeoutMs".into(), timeout_ms.to_string()));
                    if let Some(revision) = after_revision {
                        r.query.push(("revision".into(), revision.clone()));
                    }
                    r.budget_secs = Some(timeout_ms.div_ceil(1000).saturating_add(15).min(315));
                }
            }
        }
        r.segments = path.split('/').map(str::to_owned).collect();
        match self {
            Self::UnregisterProject { workspace_id, .. } => r.segments.push(workspace_id.clone()),
            Self::Session { session_id, .. } | Self::CloseSession { session_id, .. } => {
                r.segments.push(session_id.clone())
            }
            Self::RestorePane { session_id } => {
                r.segments.push(session_id.clone());
                r.segments.push("restore".into());
            }
            Self::AgentControl { op, .. } => match op {
                ferryx_agent_control_proto::AgentControlOp::Read { session_id }
                | ferryx_agent_control_proto::AgentControlOp::Send { session_id, .. }
                | ferryx_agent_control_proto::AgentControlOp::Deliver { session_id, .. }
                | ferryx_agent_control_proto::AgentControlOp::Answer { session_id, .. }
                | ferryx_agent_control_proto::AgentControlOp::Stop { session_id, .. }
                | ferryx_agent_control_proto::AgentControlOp::Wait { session_id, .. }
                | ferryx_agent_control_proto::AgentControlOp::Acknowledge { session_id, .. } => {
                    r.segments.push(session_id.clone());
                    if matches!(op, ferryx_agent_control_proto::AgentControlOp::Wait { .. }) {
                        r.segments.push("wait".into());
                    } else if matches!(
                        op,
                        ferryx_agent_control_proto::AgentControlOp::Send { .. }
                            | ferryx_agent_control_proto::AgentControlOp::Deliver { .. }
                    ) {
                        r.segments.push("send".into());
                    } else if matches!(
                        op,
                        ferryx_agent_control_proto::AgentControlOp::Answer { .. }
                    ) {
                        r.segments.push("answer".into());
                    } else if matches!(op, ferryx_agent_control_proto::AgentControlOp::Stop { .. })
                    {
                        r.segments.push("stop".into());
                    } else if matches!(
                        op,
                        ferryx_agent_control_proto::AgentControlOp::Acknowledge { .. }
                    ) {
                        r.segments.push("ack".into());
                    }
                }
                ferryx_agent_control_proto::AgentControlOp::List
                | ferryx_agent_control_proto::AgentControlOp::WaitMulti { .. }
                | ferryx_agent_control_proto::AgentControlOp::Events { .. }
                | ferryx_agent_control_proto::AgentControlOp::TurnResult { .. }
                | ferryx_agent_control_proto::AgentControlOp::Spawn { .. }
                | ferryx_agent_control_proto::AgentControlOp::HostResources(_) => {}
                // The team-machine route names its op in the path; its body names the pane.
                ferryx_agent_control_proto::AgentControlOp::Ask(_)
                | ferryx_agent_control_proto::AgentControlOp::InboxAnswer(_)
                | ferryx_agent_control_proto::AgentControlOp::InboxCancel(_)
                | ferryx_agent_control_proto::AgentControlOp::Triage(_)
                | ferryx_agent_control_proto::AgentControlOp::ScheduledSend(_)
                | ferryx_agent_control_proto::AgentControlOp::ClearUnknownDraft(_) => {}
            },
            Self::Operation { request_id } => {
                if uuid::Uuid::parse_str(request_id).is_err() {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                r.segments.push(request_id.clone());
            }
            _ => {}
        }
        macro_rules! body {
            ($request:expr, $method:expr) => {{
                r.method = $method;
                r.request_id = Some($request.request_id.clone());
                r.body = Some(
                    serde_json::to_vec($request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }};
        }
        match self {
            Self::RegisterProject { request } => body!(request, Method::POST),
            Self::UnregisterProject { request, .. } => body!(request, Method::DELETE),
            Self::CreateWorktree { request } => body!(request, Method::POST),
            Self::DeleteWorktree { request } => body!(request, Method::DELETE),
            Self::CreateSession { request } => body!(request, Method::POST),
            Self::CloseSession { request, .. } => body!(request, Method::DELETE),
            Self::RestorePane { .. } => r.method = Method::POST,
            Self::PasteUploadChunk { request } => body!(request, Method::POST),
            Self::FileRead { request } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::FileWrite { request } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::FileList { request } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::FileMkdir { request } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(request)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::LayoutPut {
                workspace_id,
                worktree_key,
                base_revision,
                tabs,
            } => {
                // The host answers a stale base with 409 + the stored document, which is the
                // caller's domain result rather than a transport error.
                r.conflict_is_answer = true;
                r.method = Method::PUT;
                // The body is the host's `LayoutPutRequest`; `worktreeKey` is omitted, not null,
                // when the document is the workspace-level one.
                let mut body = serde_json::json!({
                    "workspaceId": workspace_id,
                    "baseRevision": base_revision,
                    "tabs": tabs,
                });
                if let Some(key) = worktree_key {
                    body["worktreeKey"] = serde_json::Value::String(key.clone());
                }
                r.body = Some(
                    serde_json::to_vec(&body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::ViewPut {
                workspace_id,
                base_revision,
                worktree_order,
                read,
            } => {
                r.conflict_is_answer = true;
                r.method = Method::PUT;
                let body = m::WorkspaceViewPutRequest {
                    workspace_id: workspace_id.clone(),
                    base_revision: *base_revision,
                    worktree_order: worktree_order.clone(),
                    read: read.clone(),
                };
                r.body = Some(
                    serde_json::to_vec(&body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::SupervisorRequest { envelope: body }
            | Self::SupervisorObserve { observation: body } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
                if let Some(bot) = body
                    .get("supervisorId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|bot| !bot.is_empty())
                {
                    if bot != "default" {
                        r.bots_capability =
                            Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                    }
                    r.bot_wire_id = Some(bot.to_owned());
                }
            }
            Self::SupervisorPeerMemorySync { exchange: body } => {
                r.method = Method::POST;
                // A non-default bot exchange must never reach an older peer that would ignore
                // `supervisorId` and merge rows into its `default` store (D20/D8). Absent means
                // `default`; explicit JSON `null`, non-strings, malformed, and over-long ids are
                // refused before sending.
                if !body.is_object() {
                    return Err(ClientError::local("INVALID_REQUEST"));
                }
                match body.get("supervisorId") {
                    None => {}
                    Some(serde_json::Value::String(raw)) => {
                        let bot = ferryx_hub_proto::supervisor_home::SupervisorId::parse(raw)
                            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
                        r.bot_wire_id = Some(raw.clone());
                        if !bot.is_default() {
                            r.bots_capability =
                                Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                        }
                    }
                    Some(_) => return Err(ClientError::local("INVALID_REQUEST")),
                }
                r.body = Some(
                    serde_json::to_vec(body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::SupervisorConverse {
                input: body,
                supervisor_id,
            }
            | Self::SupervisorControl {
                action: body,
                supervisor_id,
            }
            | Self::SupervisorPeerChat {
                op: body,
                supervisor_id,
            } => {
                r.method = Method::POST;
                let effective = supervisor_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        body.get("supervisorId")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.is_empty())
                    });
                if let Some(bot) = effective.filter(|bot| *bot != "default") {
                    r.bots_capability =
                        Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                    let mut owned = body.clone();
                    if let Some(obj) = owned.as_object_mut() {
                        obj.insert("supervisorId".to_owned(), serde_json::json!(bot));
                    }
                    r.body = Some(
                        serde_json::to_vec(&owned)
                            .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                    );
                } else {
                    r.body = Some(
                        serde_json::to_vec(body)
                            .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                    );
                }
                r.bot_wire_id = Some(effective.unwrap_or("default").to_owned());
            }
            Self::SupervisorRead {
                request,
                supervisor_id,
            } => {
                r.method = Method::POST;
                let mut value = serde_json::to_value(request)
                    .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
                if let Some(bot) = supervisor_id
                    .as_deref()
                    .filter(|bot| !bot.is_empty() && *bot != "default")
                {
                    r.bots_capability =
                        Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("supervisorId".to_owned(), serde_json::json!(bot));
                    }
                }
                r.body = Some(
                    serde_json::to_vec(&value)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
                r.bot_wire_id = Some(
                    supervisor_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("default")
                        .to_owned(),
                );
            }
            Self::LaneLifecycle {
                operation,
                body,
                supervisor_id,
            } => {
                r.method = Method::POST;
                let effective = supervisor_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        body.get("supervisorId")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.is_empty())
                    });
                let mut payload = serde_json::json!({
                    "operation": operation,
                    "body": body,
                });
                if let Some(bot) = effective.filter(|bot| *bot != "default") {
                    r.bots_capability =
                        Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                    payload["supervisorId"] = serde_json::json!(bot);
                }
                r.body = Some(
                    serde_json::to_vec(&payload)
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
                r.bot_wire_id = Some(effective.unwrap_or("default").to_owned());
            }
            Self::AgentControl {
                op:
                    ferryx_agent_control_proto::AgentControlOp::Acknowledge {
                        expected_episode: Some(episode),
                        ..
                    },
                ..
            } => {
                r.body = Some(
                    serde_json::to_vec(&serde_json::json!({ "expectedEpisode": episode }))
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            // A plain read of `GET /api/v1/resources`: no body, no journal.
            Self::AgentControl {
                op: ferryx_agent_control_proto::AgentControlOp::HostResources(_),
                ..
            } => {}
            Self::AgentControl {
                op: op @ ferryx_agent_control_proto::AgentControlOp::WaitMulti { .. },
                fence,
            } => {
                r.method = Method::POST;
                r.body = Some(
                    serde_json::to_vec(&agent_control_body(op, fence.as_ref()))
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            Self::AgentControl { op, fence }
                if op.is_input_mutation() || op.team_machine_op().is_some() =>
            {
                r.method = Method::POST;
                // The request id stays off `route.request_id` so the workspace journal is not
                // consulted. Transport loss is relabeled from `agent_control_mutation_id`.
                r.body = Some(
                    serde_json::to_vec(&agent_control_body(op, fence.as_ref()))
                        .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
                if fence
                    .as_ref()
                    .is_some_and(|fence| fence.peer_supervisor_id().is_some())
                {
                    r.bots_capability =
                        Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
                }
            }
            Self::SupervisorFence {
                account,
                fence,
                supervisor_id,
            } => {
                r.method = Method::POST;
                let mut body = serde_json::json!({ "account": account, "fence": fence });
                if let Some(supervisor_id) = supervisor_id {
                    body["supervisorId"] = serde_json::json!(supervisor_id);
                }
                r.body = Some(
                    serde_json::to_vec(&body).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
                );
            }
            _ => {}
        }
        r.check_body()?;
        r.idempotent = r.method == Method::GET
            || matches!(
                self,
                // A layout write is a base-revision compare-and-set, so replaying it can only
                // produce the same accepted revision or the same conflict document.
                Self::LayoutPut { .. }
                    | Self::ViewPut { .. }
                    | Self::FileRead { .. }
                    | Self::FileWrite { .. }
                    | Self::FileList { .. }
                    | Self::FileMkdir { .. }
                    | Self::SupervisorRead { .. }
            )
            || matches!(
                self,
                Self::LaneLifecycle { operation, .. }
                    if matches!(operation.as_str(), "read" | "identities" | "import")
            )
            || matches!(
                self,
                Self::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::WaitMulti { .. },
                    ..
                }
            );
        if r.segments
            .iter()
            .any(|s| s.is_empty() || s == "." || s == ".." || s.chars().any(char::is_control))
        {
            return Err(ClientError::local("INVALID_REQUEST"));
        }
        Ok(r)
    }
}

/// The machine route of one team-machine operation: `agent-control/team/<op>`, its body the
/// payload. The host replies with the operation's own result.
pub fn team_machine_route(op: ferryx_agent_control_proto::TeamMachineOp) -> &'static str {
    use ferryx_agent_control_proto::TeamMachineOp;
    match op {
        TeamMachineOp::Ask => "agent-control/team/ask",
        TeamMachineOp::InboxAnswer => "agent-control/team/inboxAnswer",
        TeamMachineOp::InboxCancel => "agent-control/team/inboxCancel",
        TeamMachineOp::Triage => "agent-control/team/triage",
        TeamMachineOp::ScheduledSend => "agent-control/team/scheduledSend",
        TeamMachineOp::ClearUnknownDraft => "agent-control/team/clearUnknownDraft",
        TeamMachineOp::HostResources => "agent-control/team/hostResources",
    }
}

pub fn agent_control_body(
    op: &ferryx_agent_control_proto::AgentControlOp,
    fence: Option<&ferryx_agent_control_proto::fence::SupervisorFence>,
) -> serde_json::Value {
    let mut body = match op {
        ferryx_agent_control_proto::AgentControlOp::Send {
            text,
            request_id,
            expected_conversation_id,
            ..
        } => {
            let mut value = serde_json::json!({ "text": text, "requestId": request_id });
            if let (Some(expected), Some(fields)) =
                (expected_conversation_id.as_deref(), value.as_object_mut())
            {
                fields.insert("expectedConversationId".into(), serde_json::json!(expected));
            }
            value
        }
        ferryx_agent_control_proto::AgentControlOp::Deliver {
            text,
            request_id,
            observe_ms,
            expected_conversation_id,
            ..
        } => {
            let mut value = serde_json::json!({
                "text": text,
                "requestId": request_id,
                // Never 0 on the wire: its presence is what makes the host deliver.
                "observeMs": ferryx_agent_control_proto::delivery::observe_deadline(*observe_ms).as_millis() as u64,
            });
            if let (Some(expected), Some(fields)) =
                (expected_conversation_id.as_deref(), value.as_object_mut())
            {
                fields.insert("expectedConversationId".into(), serde_json::json!(expected));
            }
            value
        }
        ferryx_agent_control_proto::AgentControlOp::Answer {
            prompt_id,
            screen_revision,
            answer,
            request_id,
            ..
        } => serde_json::json!({
            "promptId": prompt_id,
            "screenRevision": screen_revision,
            "answer": answer,
            "requestId": request_id,
        }),
        ferryx_agent_control_proto::AgentControlOp::Stop { request_id, .. } => {
            serde_json::json!({ "requestId": request_id })
        }
        ferryx_agent_control_proto::AgentControlOp::Spawn { .. }
        | ferryx_agent_control_proto::AgentControlOp::WaitMulti { .. }
        | ferryx_agent_control_proto::AgentControlOp::Ask(_)
        | ferryx_agent_control_proto::AgentControlOp::InboxAnswer(_)
        | ferryx_agent_control_proto::AgentControlOp::InboxCancel(_)
        | ferryx_agent_control_proto::AgentControlOp::Triage(_)
        | ferryx_agent_control_proto::AgentControlOp::ScheduledSend(_)
        | ferryx_agent_control_proto::AgentControlOp::ClearUnknownDraft(_) => {
            // The op's own camelCase fields, minus its tag.
            let mut body = serde_json::to_value(op).unwrap_or(serde_json::Value::Null);
            if let Some(fields) = body.as_object_mut() {
                fields.remove("op");
            }
            body
        }
        ferryx_agent_control_proto::AgentControlOp::List
        | ferryx_agent_control_proto::AgentControlOp::Read { .. }
        | ferryx_agent_control_proto::AgentControlOp::Wait { .. }
        | ferryx_agent_control_proto::AgentControlOp::Events { .. }
        | ferryx_agent_control_proto::AgentControlOp::TurnResult { .. }
        | ferryx_agent_control_proto::AgentControlOp::Acknowledge { .. }
        | ferryx_agent_control_proto::AgentControlOp::HostResources(_) => serde_json::Value::Null,
    };
    if let (Some(fence), Some(fields)) = (fence, body.as_object_mut()) {
        fields.insert("supervisorFence".into(), serde_json::json!(fence.fence));
        fields.insert("supervisorAccount".into(), serde_json::json!(fence.account));
        if let Some(supervisor_id) = fence.peer_supervisor_id() {
            fields.insert("supervisorId".into(), serde_json::json!(supervisor_id));
        }
    }
    body
}

/// Budget for one vault sync exchange. A snapshot of a full vault is up to
/// `MAX_SYNC_ITEMS` records across several batches, so this is wider than the supervisor budget.
pub const VAULT_SYNC_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Largest browser message, the gateway's own limit: one encoded frame plus its metadata.
pub const BROWSER_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// One session targeted by a cross-host multi-session wait fan-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossHostWaitTarget {
    /// `None` targets the local daemon; `Some(host_id)` targets a paired host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub session_id: String,
}

/// Result returned by one host partition during [`fan_in_wait_multi`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossHostWaitHostOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub session_ids: Vec<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregated cross-host fan-in result for `wait-any` and `wait-all`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossHostWaitOutcome {
    pub mode: ferryx_agent_control_proto::WaitMode,
    pub completed: bool,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_host_id: Option<String>,
    pub hosts: Vec<CrossHostWaitHostOutcome>,
}

/// Group cross-host wait targets by `host_id`, preserving first-seen host order and deduplicating
/// session IDs within each host partition.
pub fn group_wait_targets_by_host(
    targets: &[CrossHostWaitTarget],
) -> Vec<(Option<String>, Vec<String>)> {
    let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for target in targets {
        if let Some((_, sessions)) = groups
            .iter_mut()
            .find(|(host, _)| host.as_deref() == target.host_id.as_deref())
        {
            if !sessions.iter().any(|s| s == &target.session_id) {
                sessions.push(target.session_id.clone());
            }
        } else {
            groups.push((target.host_id.clone(), vec![target.session_id.clone()]));
        }
    }
    groups
}

/// Fan out `AgentControlOp::WaitMulti` across multiple hosts (local and/or paired hosts) and
/// fan in their results according to `mode` (`WaitMode::Any` wakes on the first host that completes;
/// `WaitMode::All` collects every host partition within `timeout`).
pub async fn fan_in_wait_multi<F, Fut>(
    targets: &[CrossHostWaitTarget],
    mode: ferryx_agent_control_proto::WaitMode,
    until: &str,
    timeout_ms: u64,
    dispatch: F,
) -> CrossHostWaitOutcome
where
    F: Fn(Option<String>, ferryx_agent_control_proto::AgentControlOp) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<serde_json::Value, String>>
        + Send
        + 'static,
{
    use ferryx_agent_control_proto::{AgentControlOp, WaitMode};

    let groups = group_wait_targets_by_host(targets);
    if groups.is_empty() {
        return CrossHostWaitOutcome {
            mode,
            completed: true,
            timed_out: false,
            wake_host_id: None,
            hosts: Vec::new(),
        };
    }

    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut set = tokio::task::JoinSet::new();
    for (host_id, session_ids) in groups {
        let op = AgentControlOp::WaitMulti {
            session_ids: session_ids.clone(),
            mode,
            until: until.to_string(),
            timeout_ms,
        };
        let fut = dispatch(host_id.clone(), op);
        set.spawn(async move {
            match fut.await {
                Ok(payload) => CrossHostWaitHostOutcome {
                    host_id,
                    session_ids,
                    ok: true,
                    payload: Some(payload),
                    error: None,
                },
                Err(error) => CrossHostWaitHostOutcome {
                    host_id,
                    session_ids,
                    ok: false,
                    payload: None,
                    error: Some(error),
                },
            }
        });
    }

    let mut hosts = Vec::new();
    let mut wake_host_id = None;
    let mut timed_out = false;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            set.abort_all();
            break;
        }
        match tokio::time::timeout(remaining, set.join_next()).await {
            Err(_) => {
                timed_out = true;
                set.abort_all();
                break;
            }
            Ok(None) => break,
            Ok(Some(Ok(outcome))) => {
                let matched_any = outcome.ok
                    && outcome
                        .payload
                        .as_ref()
                        .and_then(|v| v.get("completed"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                let host_id = outcome.host_id.clone();
                hosts.push(outcome);
                if mode == WaitMode::Any && matched_any {
                    wake_host_id = host_id;
                    set.abort_all();
                    break;
                }
            }
            Ok(Some(Err(join_err))) => {
                hosts.push(CrossHostWaitHostOutcome {
                    host_id: None,
                    session_ids: Vec::new(),
                    ok: false,
                    payload: None,
                    error: Some(format!("wait task failed: {join_err}")),
                });
            }
        }
    }

    let completed = match mode {
        WaitMode::Any => !timed_out && hosts.iter().any(|h| h.ok),
        WaitMode::All => !timed_out && hosts.iter().all(|h| h.ok),
    };

    CrossHostWaitOutcome {
        mode,
        completed,
        timed_out,
        wake_host_id,
        hosts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_agent_control_proto::{
        AgentControlOp, ScheduledSendPayload, SendMode, AGENT_CONTROL_CAPABILITY,
        AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY, AGENT_CONTROL_RECEIPTS_CAPABILITY,
        CAPABILITY_UNSUPPORTED_CODE,
    };

    #[test]
    fn conversation_guard_paired_host_route_fails_closed_without_capability() {
        let older_caps = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_RECEIPTS_CAPABILITY.to_string(),
        ];
        let newer_caps = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_RECEIPTS_CAPABILITY.to_string(),
            AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY.to_string(),
        ];

        // Unguarded Send stays allowed on older hosts.
        let unguarded = Operation::AgentControl {
            op: AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "hello".into(),
                request_id: Some("r-1".into()),
                expected_conversation_id: None,
            },
            fence: None,
        };
        let unguarded_route = unguarded.route().unwrap();
        assert_eq!(unguarded_route.conversation_guard_capability, None);
        assert!(unguarded_route
            .check_conversation_guard_capability(&older_caps)
            .is_ok());

        // Guarded Send, Deliver, and ScheduledSend require AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY.
        for op in [
            AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "hello".into(),
                request_id: Some("r-2".into()),
                expected_conversation_id: Some("conv-A".into()),
            },
            AgentControlOp::Deliver {
                session_id: "s-1".into(),
                text: "hello".into(),
                request_id: "r-3".into(),
                observe_ms: 0,
                expected_conversation_id: Some("conv-A".into()),
            },
            AgentControlOp::ScheduledSend(ScheduledSendPayload {
                request_id: "r-4".into(),
                session_id: "s-1".into(),
                text: "hello".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: Some("conv-A".into()),
            }),
        ] {
            let body = agent_control_body(&op, None);
            assert_eq!(body["expectedConversationId"], "conv-A");

            let route = Operation::AgentControl { op, fence: None }.route().unwrap();
            assert_eq!(
                route.conversation_guard_capability,
                Some(AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY)
            );
            let err = route
                .check_conversation_guard_capability(&older_caps)
                .unwrap_err();
            assert_eq!(err.code, CAPABILITY_UNSUPPORTED_CODE);
            assert!(route
                .check_conversation_guard_capability(&newer_caps)
                .is_ok());
        }
    }

    #[tokio::test]
    async fn multi_wait_follow_cross_host_fan_in_any_and_all() {
        use ferryx_agent_control_proto::{WaitMode, AGENT_CONTROL_WAIT_MULTI_CAPABILITY};

        // Route check for WaitMulti on a paired host.
        let op = AgentControlOp::WaitMulti {
            session_ids: vec!["s-1".into(), "s-2".into()],
            mode: WaitMode::Any,
            until: "idle".into(),
            timeout_ms: 5_000,
        };
        let route = Operation::AgentControl {
            op: op.clone(),
            fence: None,
        }
        .route()
        .unwrap();
        assert_eq!(route.method, Method::POST);
        assert_eq!(route.segments, vec!["agent-control", "wait-multi"]);
        assert!(route.idempotent);
        assert!(route.body.is_some());
        assert_eq!(route.capability, Some(AGENT_CONTROL_WAIT_MULTI_CAPABILITY));

        let targets = vec![
            CrossHostWaitTarget {
                host_id: Some("host-a".into()),
                session_id: "s-a1".into(),
            },
            CrossHostWaitTarget {
                host_id: Some("host-b".into()),
                session_id: "s-b1".into(),
            },
            CrossHostWaitTarget {
                host_id: Some("host-a".into()),
                session_id: "s-a2".into(),
            },
        ];

        // WaitMode::Any wakes immediately on the fastest host (host-b).
        let any_out = fan_in_wait_multi(
            &targets,
            WaitMode::Any,
            "idle",
            5_000,
            |host, _op| async move {
                if host.as_deref() == Some("host-b") {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                } else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Ok(serde_json::json!({ "completed": true, "host": host }))
            },
        )
        .await;
        assert!(any_out.completed);
        assert!(!any_out.timed_out);
        assert_eq!(any_out.wake_host_id.as_deref(), Some("host-b"));

        // WaitMode::All collects both host partitions.
        let all_out = fan_in_wait_multi(
            &targets,
            WaitMode::All,
            "idle",
            5_000,
            |host, op| async move {
                let count = match op {
                    AgentControlOp::WaitMulti { session_ids, .. } => session_ids.len(),
                    _ => 0,
                };
                Ok(serde_json::json!({ "completed": true, "host": host, "count": count }))
            },
        )
        .await;
        assert!(all_out.completed);
        assert!(!all_out.timed_out);
        assert_eq!(all_out.hosts.len(), 2);
        let host_a = all_out
            .hosts
            .iter()
            .find(|h| h.host_id.as_deref() == Some("host-a"))
            .unwrap();
        assert_eq!(host_a.session_ids, vec!["s-a1", "s-a2"]);
    }

    #[test]
    fn lane_lifecycle_route_uses_2mib_limits_top_level_supervisor_id_and_safe_idempotency() {
        for (op, expected_idempotent) in [
            ("read", true),
            ("identities", true),
            ("import", true),
            ("order", false),
            ("apply", false),
        ] {
            let route = Operation::LaneLifecycle {
                operation: op.into(),
                body: serde_json::json!([]),
                supervisor_id: Some("ops".into()),
            }
            .route()
            .expect("lane lifecycle route");
            assert_eq!(route.request_limit, m::SUPERVISOR_READ_JSON_MAX_BYTES);
            assert_eq!(route.response_limit, m::SUPERVISOR_READ_JSON_MAX_BYTES);
            assert_eq!(route.idempotent, expected_idempotent, "op={op}");
            assert_eq!(
                route.bots_capability,
                Some(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY)
            );
            assert_eq!(route.bot_wire_id.as_deref(), Some("ops"));
            let wire: serde_json::Value =
                serde_json::from_slice(route.body.as_deref().expect("json body")).unwrap();
            assert_eq!(wire["operation"], op);
            assert_eq!(wire["supervisorId"], "ops");
            assert_eq!(wire["body"], serde_json::json!([]));
        }

        // Default bot omits bots_capability and top-level supervisorId.
        let default_route = Operation::LaneLifecycle {
            operation: "order".into(),
            body: serde_json::json!({ "workspaceId": "ferryx", "identifiers": [] }),
            supervisor_id: Some("default".into()),
        }
        .route()
        .expect("default lane lifecycle route");
        assert_eq!(default_route.bots_capability, None);
        let wire: serde_json::Value =
            serde_json::from_slice(default_route.body.as_deref().expect("json body")).unwrap();
        assert!(wire.get("supervisorId").is_none());
    }

    #[test]
    fn browser_engine_status_and_install_routes_require_headless_capability_and_safe_idempotency() {
        let status = Operation::BrowserEngineStatus
            .route()
            .expect("status route");
        assert_eq!(status.method, Method::GET);
        assert_eq!(status.segments, vec!["browser", "engine"]);
        assert_eq!(
            status.capability,
            Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY)
        );
        assert!(status.idempotent);

        let install = Operation::BrowserEngineInstall
            .route()
            .expect("install route");
        assert_eq!(install.method, Method::POST);
        assert_eq!(install.segments, vec!["browser", "engine", "install"]);
        assert_eq!(
            install.capability,
            Some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY)
        );
        assert!(!install.idempotent);
    }
}
