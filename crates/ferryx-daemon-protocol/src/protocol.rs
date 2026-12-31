//! Daemon wire models, capability names and helpers that need nothing from the backend.
//! `ferryx`'s `daemon::protocol` re-exports them beside its requests and responses.

use crate::tunnel::{TunnelHostIdentity, TunnelSpec, TunnelView};
use bytes::{Bytes, BytesMut};
use ferryx_agent_control_proto::{
    INBOX_ASK_V1, RESOURCE_PRESSURE_V1, SCHEDULED_SEND_V1, SESSION_TRIAGE_V1,
};
use ferryx_foundation::agent_session::AgentProviderSession;
use serde::{Deserialize, Serialize};

pub use crate::browser_registry::*;
pub use crate::browser_sync::*;

/// Local owner sockets serve `SubscribeGrid` frames from the daemon's shared screen mirror.
pub const GRID_FRAMES_CAPABILITY: &str = "gridFramesV1";

/// The daemon serves `PairedBrowserAttach`.
pub const PAIRED_BROWSER_CAPABILITY: &str = "pairedBrowserV1";

/// Batched terminal identities for listing without per-session requests.
pub const LIST_SESSION_SUMMARIES_CAPABILITY: &str = "listSessionSummariesV1";

/// On-demand process listing and force-termination in the Resource Viewer.
pub const RESOURCE_PROCESSES_CAPABILITY: &str = "resourceProcessesV1";

/// Daemon-side macOS TCC status/prompt RPCs (`PermissionsStatus`, `RequestPermission`).
pub const DAEMON_PERMISSIONS_CAPABILITY: &str = "daemonPermissionsV1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionStatus {
    Granted,
    Denied,
    NotDetermined,
    Unsupported,
    /// The OS manages this externally; Ferryx cannot query it authoritatively.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonPermissionsSnapshot {
    pub full_disk_access: PermissionStatus,
    pub accessibility: PermissionStatus,
    pub screen_recording: PermissionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_name: Option<String>,
}

pub const AGENT_LAUNCH_PROFILE_CAPABILITY: &str = "agentLaunchProfileV1";

/// Advertised in `HandshakeOk.capabilities` (and `GetCapabilities`) by a daemon whose
/// handshake already carries its full capability list, so clients skip a follow-up
/// `GetCapabilities` round trip when a capability is absent.
pub const HANDSHAKE_FULL_CAPABILITIES_V1: &str = "handshakeFullCapabilitiesV1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummaryEntry {
    pub session_id: String,
    pub cwd: Option<String>,
    pub running: bool,
    pub daemon_epoch: Option<String>,
    pub incarnation: Option<String>,
    /// See `DaemonSessionDetails::target_epoch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_epoch: Option<String>,
    /// See [`PaneContinuity`]. Absent from older daemons.
    #[serde(
        default,
        deserialize_with = "deserialize_lenient_continuity",
        skip_serializing_if = "Option::is_none"
    )]
    pub continuity: Option<PaneContinuity>,
}

/// Capability name of a host that restores its own panes after an abnormal loss.
pub const PANE_CONTINUITY_CAPABILITY: &str = "paneContinuityV1";
/// The daemon keeps a user close of a paired session until its owner answers. An older daemon
/// only detaches the proxy and reports the close as done.
pub const PAIRED_CLOSE_INTENT_CAPABILITY: &str = "pairedCloseIntentV1";
/// The daemon refuses a `LayoutGet { mustBeCurrent: true }` it could only answer with the copy it
/// keeps of an unreachable target's layout. An older daemon ignores the field.
pub const LAYOUT_CURRENT_READ_CAPABILITY: &str = "layoutCurrentReadV1";

/// Capability name of a host that holds each workspace's worktree order and unread marks.
pub const WORKSPACE_VIEW_CAPABILITY: &str = "workspaceViewV1";

/// Error code of a `RetryPaneRestore` for a pane that cannot be restored.
pub const PANE_NOT_RESTORABLE: &str = "PANE_NOT_RESTORABLE";

/// How the owning daemon's recovery of one pane stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneContinuityState {
    #[default]
    None,
    Restoring,
    Restored,
    Interrupted,
    Failed,
}

/// How the request ids of panes opened by the MCP server start; no desktop shows those by itself.
pub const MCP_REQUEST_PREFIX: &str = "mcp-";

/// The owning daemon's continuity record of one pane, as its session rows carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneContinuity {
    pub state: PaneContinuityState,
    /// The owning daemon restores this pane itself, so a client must not resume it.
    pub owned: bool,
    /// The lost session this one replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The workspace whose layouts have to show this running pane: it was opened for someone, and
    /// no layout ever named it. Absent from older daemons, and for a pane that needs no tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaits_tab_in: Option<String>,
    /// With `awaits_tab_in`: no desktop opened the pane, or the one that did had its time, so none is
    /// about to give it a tab and any may do so at once. Not told by older daemons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unclaimed: bool,
    /// A supervisor started this pane for its own work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// In the answer about a session that exited: whether a later start of the daemon can offer the
    /// pane again, so that no client drops its tab. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub may_return: Option<bool>,
}

/// `deserialize_with` of every `continuity` field. A malformed value, or a state added by a newer
/// host, reads as absent so that it never takes the session row or its list down with it.
pub fn deserialize_lenient_continuity<'de, D>(
    deserializer: D,
) -> Result<Option<PaneContinuity>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// `details` of the not-found answer for a session id that another one replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplacementSessionDetails {
    pub replacement_session_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridResize {
    pub cols: u16,
    pub rows: u16,
}

/// Advertised only by local transports with SSH tunnel support.
pub const SSH_TUNNEL_CAPABILITY: &str = "sshTunnelV1";

pub const LOCAL_SPLIT_LIFECYCLE_CAPABILITY: &str = "localSplitLifecycleV1";

/// Advertised in `GetCapabilities` by a daemon that serves `PasteWrite`/`CancelPaste`.
pub const PASTE_CANCEL_CAPABILITY: &str = "pasteCancelV1";

/// The `Error` code of a `CloseWorkspaceSessions` that failed, so it is never mistaken for the
/// code-less "Malformed request" of a daemon that predates the request.
pub const CLOSE_WORKSPACE_SESSIONS_FAILED: &str = "CLOSE_WORKSPACE_SESSIONS_FAILED";

/// Advertised in `GetCapabilities` by a daemon that serves `CloseWorkspaceSessions`.
pub const CLOSE_WORKSPACE_SESSIONS_CAPABILITY: &str = "closeWorkspaceSessionsV1";

/// Optional desktop lifecycle operations; never send them without negotiating this capability.
pub const LANE_LIFECYCLE_CAPABILITY: &str = "laneLifecycleV1";

/// Advertised in `GetCapabilities` by a daemon that serves `AgentPromptGet`/`AgentPromptAnswer`.
pub const AGENT_PROMPT_CAPABILITY: &str = "agentPromptV1";

/// Advertised in `GetCapabilities` by a daemon that serves `AgentPromptResolveAmbiguous`.
///
/// Additive to [`AGENT_PROMPT_CAPABILITY`], not a bump of it: a predecessor advertises
/// `agentPromptV1` and answers prompt reads and answers, but it cannot decode this request at
/// all. The caller therefore negotiates this name on the very connection that would carry the
/// request, instead of inferring support from the older name.
pub const AGENT_PROMPT_RESOLVE_AMBIGUOUS_CAPABILITY: &str = "agentPromptResolveAmbiguousV1";

/// Advertised in `GetCapabilities` by a daemon that serves `ReferenceChatFile`, the request that
/// forwards a pane's chat file operations to the paired host owning it.
///
/// A daemon older than the GUI cannot decode the request and answers it with a code-less
/// `Malformed request`, so the GUI negotiates this name first and never sends one to it.
pub const PANE_CHAT_FORWARD_CAPABILITY: &str = "paneChatForwardV1";

/// Advertised in `GetCapabilities` by a daemon that serves desktop reference-chat v2 kinds
/// (`control`, `resolvePrompt`, `payload`, `image`, `workspaceFiles`) and daemon-owned local
/// `ReferenceChatFile` staging/removal.
pub const DESKTOP_REFERENCE_CHAT_V2_CAPABILITY: &str = "desktopReferenceChatV2";

/// Advertised in `GetCapabilities` by a daemon that spawns `TerminalStartup::AgentLaunch`.
pub const AGENT_LAUNCH_CAPABILITY: &str = "agentLaunchV1";

/// Advertised in `GetCapabilities` by a daemon that spawns `TerminalStartup::SetupCommand`.
pub const SETUP_COMMAND_CAPABILITY: &str = "setupCommandV1";

/// Advertised in `GetCapabilities` by a daemon that spawns `TerminalStartup::Shell`.
pub const SHELL_ENV_CAPABILITY: &str = "shellEnvV1";

/// Advertised in `GetCapabilities` by a daemon that serves `AgentMemoryBlock`.
pub const AGENT_MEMORY_BLOCK_CAPABILITY: &str = "agentMemoryBlockV1";

/// Advertised in `GetCapabilities` by a daemon that honours `Attach { controlOnly: true }`.
pub const CONTROL_STREAM_CAPABILITY: &str = "controlStreamV1";

/// Advertised by a daemon that answers `Attach { binaryOutput: true }` with
/// `AttachOk { binaryOutput: true }` and then writes the stream as binary frames (see
/// [`encode_daemon_stream_message`]). The acknowledgement, not the advertisement, switches the
/// framing: a route that cannot serve binary (a legacy peer, an older daemon that ignores the
/// field) answers without it and keeps newline-delimited JSON.
pub const BINARY_STREAM_CAPABILITY: &str = "binaryStreamV1";

/// Advertised in `GetCapabilities` by a daemon built with the `remote-desktop` feature, which
/// serves `RemoteDesktopHost{Get,Set,Respond}`. Consent prompts reach the GUI as the remote event
/// `rd-host-consent` `{requestId, clientName}`.
pub const REMOTE_DESKTOP_CAPABILITY: &str = "remoteDesktopV1";

/// Advertised beside [`REMOTE_DESKTOP_CAPABILITY`] by a daemon whose host takes the guest
/// microphone grant (`allowMicrophone` on `RemoteDesktopHostSet`), reports `mic` in
/// [`RdHostState`] and serves `RemoteDesktopHostMicRefresh`. Without it the GUI asks the owner to
/// update the background service instead of sending a grant the daemon would drop.
pub const REMOTE_DESKTOP_MIC_CAPABILITY: &str = "remoteDesktopMicV1";

/// Advertised beside [`REMOTE_DESKTOP_CAPABILITY`] by a daemon whose host serves RD agent
/// automation (`POST /api/v1/remote-desktop/agent` and `DaemonRequest::RemoteDesktopAgent`).
pub const REMOTE_DESKTOP_AGENT_CAPABILITY: &str = "remoteDesktopAgentV1";

/// Advertised in `GetCapabilities` by a daemon that serves `DaemonRequest::RemoteDesktopShare`.
/// A daemon without remote desktop still forwards it to a paired host.
pub const REMOTE_DESKTOP_SHARE_CAPABILITY: &str = "remoteDesktopShareV1";

/// Supervisor chat ops (`DaemonRequest::SupervisorChatV1`).
pub const SUPERVISOR_CHAT_CAPABILITY: &str = "supervisorChatV1";

/// Agent guard rules (`AgentGuardRules{Get,Set}`) and the [`AgentGuardEvent`] stream.
pub const AGENT_GUARD_V1: &str = "agentGuardV1";

/// Sequenced terminal input with `InputAck` / `InputReset` control frames.
pub const INPUT_ACK_V1: &str = "inputAckV1";

/// Replay-safe input: a retried write with the same identity is applied at most once.
pub const REPLAY_SAFE_V1: &str = "replaySafeV1";

/// Peers exchange `schemaMajor` / `schemaFingerprint` and classify their skew.
pub const SCHEMA_GATE_V1: &str = "schemaGateV1";

/// Device log collection.
pub const DEVICE_LOGS_V1: &str = "deviceLogsV1";

/// History search across providers ([`HistorySearchCrossProviderReq`]).
pub const HISTORY_SEARCH_V1: &str = "historySearchV1";
pub const HISTORY_READ_V1: &str = "historyReadV1";

/// Commit attribution ([`CommitOwnerResolveReq`]).
pub const COMMIT_ATTRIBUTION_V1: &str = "commitAttributionV1";

/// Provider account profiles and their fallback chain.
pub const ACCOUNT_PROFILES_V1: &str = "accountProfilesV1";

/// Worktree custody: who holds a managed worktree.
pub const WORKTREE_CUSTODY_V1: &str = "worktreeCustodyV1";

/// Loopback previews of a host's dev servers.
pub const PREVIEW_LOOPBACK_V1: &str = "previewLoopbackV1";

/// Every team-machine capability, in declaration order.
pub const TEAM_MACHINE_CAPABILITIES: [&str; 15] = [
    AGENT_GUARD_V1,
    INBOX_ASK_V1,
    SESSION_TRIAGE_V1,
    SCHEDULED_SEND_V1,
    INPUT_ACK_V1,
    REPLAY_SAFE_V1,
    SCHEMA_GATE_V1,
    DEVICE_LOGS_V1,
    HISTORY_SEARCH_V1,
    HISTORY_READ_V1,
    COMMIT_ATTRIBUTION_V1,
    ACCOUNT_PROFILES_V1,
    RESOURCE_PRESSURE_V1,
    WORKTREE_CUSTODY_V1,
    PREVIEW_LOOPBACK_V1,
];

/// Error code of a `PasteWrite` chunk that was refused or unwound by `CancelPaste`. Its
/// details carry the exact `bytesWritten` of that chunk.
pub const PASTE_CANCELLED_CODE: &str = "PASTE_CANCELLED";

/// Error code of a `PasteWrite` chunk naming a paste this daemon does not hold (evicted,
/// expired, or registered with a predecessor before a handover). Nothing was written, and
/// unlike a cancellation no control path closes the paste's framing, so the writer must.
pub const PASTE_UNKNOWN_CODE: &str = "PASTE_UNKNOWN";

/// Error code a daemon that knows the agent integration requests puts on every failure of them,
/// so a client can tell such a failure from an older daemon's untyped "malformed request" reply.
pub const AGENT_INTEGRATION_ERROR_CODE: &str = "AGENT_INTEGRATION_FAILED";

/// Error code a daemon that knows the scrollback persistence requests puts on failures, so clients
/// can distinguish persistence errors from an older daemon's untyped malformed-request reply.
pub const SCROLLBACK_PERSISTENCE_ERROR_CODE: &str = "SCROLLBACK_PERSISTENCE_FAILED";

pub const LOCAL_SPLIT_VALIDITY_MS: u64 = 600_000;

pub const ATTEMPT_TOTAL_BUDGET_MS: u64 = 15_000;

pub const STAGE_CREATE_OR_STATUS_MAX_MS: u64 = 9_000;

pub const STAGE_ATTACH_OR_LISTENER_MAX_MS: u64 = 4_000;

pub const STAGE_PRESENTATION_MAX_MS: u64 = 2_000;

pub const STAGE_CWD_PROBE_MAX_MS: u64 = 500;

pub const CANCEL_ACK_MAX_MS: u64 = 3_000;

pub const DAEMON_CANCEL_CLEANUP_MAX_MS: u64 = 2_500;

pub const WARM_NATIVE_READY_TARGET_MS: u64 = 2_000;

#[inline]
pub fn clip_stage_budget(remaining_total_ms: u64, stage_cap_ms: u64) -> u64 {
    remaining_total_ms.min(stage_cap_ms)
}

/// Tauri identity: epochs remain decimal strings across JavaScript boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitIdentity {
    pub request_id: String,
    pub origin_epoch: String,
    pub expires_at_unix_ms: u64,
}

/// Daemon admission envelope. Attempt budget is deliberately not identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSplitEnvelope {
    pub origin_epoch: u64,
    pub expires_at_unix_ms: u64,
    pub remaining_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitOwnership {
    Created,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitUnknownReason {
    EpochChanged,
    PublicationUncertain,
}

/// A failed operation proves no child exists; false is not a legal wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct SplitNoChild;

impl TryFrom<bool> for SplitNoChild {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        if value {
            Ok(Self)
        } else {
            Err("noChild must be true")
        }
    }
}

impl From<SplitNoChild> for bool {
    fn from(_: SplitNoChild) -> Self {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitAttachAttempt {
    pub identity: SplitIdentity,
    pub frontend_session_id: String,
    pub generation: u64,
    pub remaining_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitDelivery {
    NotSent,
    Ambiguous,
    Confirmed,
}

/// IpcErrorCode::from_code_str maps these codes to typed Spawn variants.
pub const SPAWN_REQUEST_CONFLICT: &str = "SPAWN_REQUEST_CONFLICT";

pub const SPAWN_REQUEST_EXPIRED: &str = "SPAWN_REQUEST_EXPIRED";

pub const SPAWN_EPOCH_CHANGED: &str = "SPAWN_EPOCH_CHANGED";

pub const SPAWN_ATTEMPT_TIMEOUT: &str = "SPAWN_ATTEMPT_TIMEOUT";

pub const SPAWN_CANCELLED: &str = "SPAWN_CANCELLED";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySegmentWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(with = "base64_serde")]
    pub bytes: Bytes,
}

/// Rebuilds the flat history of an answer to `Attach { historyAsSegments: true }` (an `AttachOk`
/// or a `replayGap` frame), which leaves `history` empty when the segments tile it, and points
/// each segment into the rebuilt buffer so the replay is held once. An answer that carries its
/// flat history (an older daemon, a legacy peer) is left as it is.
pub fn restore_segmented_history(history: &mut Bytes, segments: &mut [HistorySegmentWire]) {
    if !history.is_empty() || segments.is_empty() {
        return;
    }
    let mut flat = BytesMut::with_capacity(segments.iter().map(|s| s.bytes.len()).sum());
    for segment in segments.iter() {
        flat.extend_from_slice(&segment.bytes);
    }
    let flat = flat.freeze();
    let mut start = 0;
    for segment in segments.iter_mut() {
        let end = start + segment.bytes.len();
        segment.bytes = flat.slice(start..end);
        start = end;
    }
    *history = flat;
}

fn deserialize_optional_provider_session<'de, D>(
    deserializer: D,
) -> Result<Option<AgentProviderSession>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|candidate| serde_json::from_value(candidate).ok()))
}

/// Decodes an optional field added after the frame shipped, so a value this build does not know
/// (a newer peer's variant) reads as absent instead of failing the whole frame.
pub fn deserialize_lenient_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|candidate| serde_json::from_value(candidate).ok()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContinueMode {
    Fork,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TerminalStartup {
    /// Compatibility field only: must equal the daemon-configured inventory location.
    /// The daemon resolves the registered project and enabled host from disk.
    #[serde(rename_all = "camelCase")]
    RemoteSsh { host_store_path: std::path::PathBuf },
    #[serde(rename_all = "camelCase")]
    PairedDaemon {
        host_id: String,
        remote_workspace_id: String,
    },
    #[serde(rename_all = "camelCase")]
    AgentResume {
        agent_type: String,
        provider_session: AgentProviderSession,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ferryx_agent_control_proto::LaunchProfile>,
    },
    /// Host-validated continuation. The client names the source session and mode; the host
    /// builds argv and never accepts a client argv array.
    #[serde(rename_all = "camelCase")]
    AgentContinue {
        agent_type: String,
        provider_session: AgentProviderSession,
        mode: ContinueMode,
    },
    /// A fresh agent launch: the command and args the desktop agent settings resolved.
    /// `account_id` is the account profile the person picked for this launch; the daemon
    /// resolves its managed home (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`). Absent, the agent
    /// starts on its default account. An older daemon ignores it.
    #[serde(rename_all = "camelCase")]
    AgentLaunch {
        command: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ferryx_agent_control_proto::LaunchProfile>,
    },
    /// A repository's worktree setup command, typed by the user into its settings. The daemon
    /// runs it under `/bin/sh -c` on macOS/Linux and under PowerShell on Windows, then leaves
    /// the pane in the user's shell.
    #[serde(rename_all = "camelCase")]
    SetupCommand { command: String },
    /// The user's shell with the environment variables of the terminal profile in use. The
    /// daemon sets them on the shell and keeps no copy.
    #[serde(rename_all = "camelCase")]
    Shell {
        env: std::collections::BTreeMap<String, String>,
    },
}

pub mod base64_serde {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde::{de, Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S, T>(bytes: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: AsRef<[u8]>,
    {
        serializer.collect_str(&base64::display::Base64Display::new(
            bytes.as_ref(),
            &STANDARD,
        ))
    }

    /// Decodes straight from the borrowed or transient input string; no owned copy first.
    struct Base64Visitor;

    impl<'de> de::Visitor<'de> for Base64Visitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
            STANDARD.decode(value.as_bytes()).map_err(E::custom)
        }

        fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Vec<u8>, E> {
            STANDARD.decode(value.as_bytes()).map_err(E::custom)
        }
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: From<Vec<u8>>,
    {
        deserializer.deserialize_str(Base64Visitor).map(T::from)
    }
}

/// Why a session's process ended, recorded next to its exit code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ExitReason {
    /// The program returned by itself (`exit`, Ctrl-D, the end of a script), with any code.
    NormalExit,
    /// Ferryx ended it because its close was requested: the pane was closed, stopped or hibernated.
    UserClosed,
    /// A signal Ferryx's close did not send ended it.
    Signalled { signal: i32 },
    /// The kernel killed it for memory.
    OomKilled,
    /// It outlived the daemon that started it. The daemon that took it over is not its parent, so
    /// how it ended cannot be read.
    Handover,
    /// It died of a fault without anyone ending it: a Windows exception, or Ferryx losing the
    /// output of a running program and ending it. A fault on Unix is its signal.
    Crashed,
    /// Nothing says why, or a newer peer sent a reason this build does not know.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryAuthorityEvidence {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The recovery owner's own reason text, not why the process ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
    /// Why the process ended, with an `affirmative_exit`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_option"
    )]
    pub process_exit_reason: Option<ExitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_paired_proxy: Option<bool>,
}

/// Live attach streams of one session as counted by the daemon serving it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamAttachmentCounts {
    pub output: u32,
    pub control: u32,
}

/// One action on a lane's goal contract, as the desktop (`cmd_supervisor_goal`), the CLI
/// (`ferryx-cli supervisor goal`) and the daemon wire carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorGoalAction {
    /// Create or replace the lane's contract. Mode and turn limit keep their current values
    /// (or the defaults for a new contract) when omitted.
    Set {
        lane_key: String,
        requirements: Vec<ferryx_hub_proto::goals::RequirementSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ferryx_hub_proto::goals::GoalMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_limit: Option<u32>,
    },
    Show {
        lane_key: String,
    },
    Mode {
        lane_key: String,
        mode: ferryx_hub_proto::goals::GoalMode,
    },
    /// Send the lane's proposal awaiting approval, once. Nothing awaiting is REQUEST_CONFLICT.
    Approve {
        lane_key: String,
    },
    /// Drop the lane's proposal awaiting approval without sending it.
    Discard {
        lane_key: String,
    },
    AcceptRevision {
        id: i64,
    },
    RejectRevision {
        id: i64,
    },
}

impl SupervisorGoalAction {
    /// The lane the action names; revision actions name a revision id instead.
    pub fn lane_key(&self) -> Option<&str> {
        match self {
            Self::Set { lane_key, .. }
            | Self::Show { lane_key }
            | Self::Mode { lane_key, .. }
            | Self::Approve { lane_key }
            | Self::Discard { lane_key } => Some(lane_key),
            Self::AcceptRevision { .. } | Self::RejectRevision { .. } => None,
        }
    }

    /// Show is the only action that changes nothing.
    pub fn mutates(&self) -> bool {
        !matches!(self, Self::Show { .. })
    }
}

/// Submit owner work bound to an existing pane, or read one goal's dispatch status. Gated by
/// `supervisorDispatchV1`; carried only on the local daemon socket, so any same-uid local
/// process can send it. `status` writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorDispatchAction {
    /// Admit `work` on behalf of the installation owner (adapter `cli`, dedupe id `message_id`). With
    /// `session_id` the goal is bound at admission to that existing pane on `host_id`.
    Submit {
        message_id: String,
        body: String,
        host_id: Option<String>,
        session_id: Option<String>,
        work: Box<ferryx_hub_proto::supervisor::SubmitWork>,
    },
    /// The goal's state, binding and every dispatch with its receipts.
    Status { goal_id: String },
}

impl SupervisorDispatchAction {
    pub fn mutates(&self) -> bool {
        matches!(self, Self::Submit { .. })
    }
}

/// Read the retained mhc supervisor engine, or ask it for one structured judgment. Gated by
/// `supervisorEngineV1`. Neither action writes goals or dispatches, nor types into a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorEngineAction {
    /// Engine health, persisted role bindings and the supervisor's recent pane input.
    Status,
    /// One structured judgment through the supervisor judge (a `judge_calls` row).
    Assess { prompt: String },
    /// The goal's real gap assessment (its contract, evidence and recent turns), attributed to
    /// the goal and recorded like every engine call. Writes no goal, dispatch or contract.
    AssessGoal { goal_id: String },
}

/// A read of the unified supervisor the desktop view needs besides the snapshot: one project's
/// owner-message conversation after a cursor, or the memory receipts. Gated by
/// `supervisorReadV1`. Nothing is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "view",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorReadAction {
    Conversation {
        project_id: String,
        #[serde(default)]
        after: Option<i64>,
    },
    Memory,
    /// The app transcript after a message-id cursor.
    Transcript {
        #[serde(default)]
        cursor: Option<i64>,
    },
    /// The supervisor snapshot (`DaemonRequest::SupervisorSnapshot`'s answer): lanes, watched
    /// panes, actions and the unified supervisor. A holder serving a standby's paired read adds
    /// `selfHostIdOnHolder` and `hostMachines` to it.
    Snapshot,
    /// The panel snapshot (`PanelSnapshot`): sessions, handling, log, rules, decisions.
    Panel,
    /// The pull-request lane (`PrLane`): PRs ordered by who acts next, plus the `gh` outage.
    Prs,
    /// This computer's sessions as the fleet read maps them (`FleetSession[]`).
    Fleet,
    /// Whether this daemon serves the supervisor or stands by for a holder:
    /// `{standby, holderMachineId, holderLabel}`. Read by `ferryx-cli mcp` before it opens
    /// the hub database.
    Role,
}

/// Wire ids are bare strings; convert to registry newtypes at the daemon boundary.
/// Exactly one of `spec` and `spec_id` must be present. A missing host revision is
/// wire-compatible with older callers but MUST be refused as `host_revision_stale`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "TunnelStartRequestWire")]
pub struct TunnelStartRequest {
    pub host_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<TunnelSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TunnelStartRequestWire {
    host_id: String,
    spec: Option<TunnelSpec>,
    spec_id: Option<String>,
    host_revision: Option<u64>,
}

impl TryFrom<TunnelStartRequestWire> for TunnelStartRequest {
    type Error = &'static str;

    fn try_from(wire: TunnelStartRequestWire) -> Result<Self, Self::Error> {
        if wire.spec.is_some() == wire.spec_id.is_some() {
            return Err("exactly one of spec or specId is required");
        }
        Ok(Self {
            host_id: wire.host_id,
            spec: wire.spec,
            spec_id: wire.spec_id,
            host_revision: wire.host_revision,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStopRequest {
    pub runtime_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelListRequest {}

/// Missing identity records no tuple for the bumped revision. A subsequent start
/// accepts and records its host tuple, as for a pre-feature host record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelInvalidateHostRequest {
    pub host_id: String,
    pub host_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<TunnelHostIdentity>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelSpecsSaveRequest {
    pub host_id: String,
    pub specs: Vec<TunnelSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub discard_invalid: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelSpecsResetRequest {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelForgetHostRequest {
    pub host_id: String,
}

/// Accepted starts return Ok even on first-attempt terminal runtime failures
/// (port_in_use, credential_unavailable, unsupported_config, auth_failed,
/// host_key_rejected): the view is Failed with its failure code. unsupported_config
/// carries its qualifier only in view.failurePiece, never in an Err's details.
/// Quick transient failure or the 10-second first-attempt deadline returns Ok with
/// Reconnecting + host_unreachable, also recorded in the registry until listening.
/// Refusals mean no tunnel was considered: host_revision_stale, host_disabled,
/// host_not_found (NotFound + details.reason, after revision/store-health checks
/// and a clean host-store read missing the id, with zero spawns),
/// tunnel_spec_not_found, unsupported_platform,
/// corrupt_store, unsupported_version, local_only, daemon_shutting_down,
/// store_lock_unavailable (Unsupported), or empty_config_unwritable. GUI refusals
/// UnsupportedCapability and remote_gateway_route remain Errs too.
/// An unchanged listening start is idempotent. Saved spec ids identify entries;
/// ad-hoc identity is (host_id, remote_host, remote_port), plus a supplied port
/// compared to the current reported port, excluding id/label/enabled. Failed entries
/// are retained and replaced in place (same runtime id, re-armed generation, cleared
/// failure). Failed entries hold no live child or port after exit; a draining
/// generation keeps its port reservation until the post-wait watch observes exit.
/// Restore preserves an originally allocated port's allocation origin so
/// port_in_use can reallocate once, even when Restore supplies the reported port.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStartResponse {
    pub view: TunnelView,
    pub accepted_revision: u64,
}

/// Idempotent: an unknown or already removed runtime returns Ok with stopped=false.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStopResponse {
    pub stopped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelInvalidateHostResponse {
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTunnelDefinitions {
    pub host_id: String,
    pub specs: Vec<TunnelSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRevision {
    pub host_id: String,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreStatusKind {
    Ok,
    Corrupt,
    Partial,
    UnsupportedVersion,
}

/// Partial exactly when invalid_hosts is nonempty. UnsupportedVersion denotes a
/// valid newer file and must not offer reset/discard recovery controls.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreStatus {
    pub kind: StoreStatusKind,
    pub path: String,
    pub invalid_hosts: Vec<String>,
    pub quarantined_path: Option<String>,
}

/// Every list re-reads store health and includes saved-but-stopped definitions with
/// their host ownership. Clients read revisions here, never invent them for start/save.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelListResponse {
    pub views: Vec<TunnelView>,
    pub definitions: Vec<HostTunnelDefinitions>,
    pub host_revisions: Vec<HostRevision>,
    pub definitions_revision: u64,
    pub store_status: StoreStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelSpecsSaveResponse {
    pub definitions_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelSpecsResetResponse {
    pub quarantined_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelForgetHostResponse {
    pub removed: u32,
}

/// The allowlist of desktop chat-lens operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopReferenceChatKind {
    History,
    Prompt,
    Submit,
    Stop,
    Answer,
    Control,
    ResolvePrompt,
    Payload,
    Image,
    WorkspaceFiles,
    /// The pane's send queue: list, enqueue, edit, remove, send now and retry.
    Queue,
}

impl DesktopReferenceChatKind {
    pub fn is_read(self) -> bool {
        matches!(
            self,
            Self::History | Self::Prompt | Self::Payload | Self::Image | Self::WorkspaceFiles
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopReferenceChatRequest {
    pub kind: DesktopReferenceChatKind,
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_desktop_reference_target")]
    pub target: ferryx_remote_chat::types::ReferenceTargetRef,
    #[serde(default)]
    pub registry_id: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Accepts the frontend's nested `{target, providerSessionId}` and the flattened Rust wire.
fn deserialize_desktop_reference_target<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ferryx_remote_chat::types::ReferenceTargetRef, D::Error> {
    use ferryx_remote_chat::types::ReferenceTargetRef;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Nested {
        target: ferryx_foundation::scoped_contracts::TargetRef,
        #[serde(default)]
        provider_session_id: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Nested(Nested),
        Flat(ReferenceTargetRef),
    }
    Ok(match Wire::deserialize(deserializer)? {
        Wire::Nested(Nested {
            target,
            provider_session_id: Some(provider),
        }) if !provider.trim().is_empty() => {
            ReferenceTargetRef::with_provider_session(target, provider)
        }
        Wire::Nested(Nested { target, .. }) => ReferenceTargetRef::without_provider_session(target),
        Wire::Flat(target) => target,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopReferenceChatReply {
    pub status: u16,
    pub body: serde_json::Value,
}

/// One chat-file operation the desktop lens asks the daemon to forward for a proxy pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ReferenceChatFileOp {
    /// `params` is the frozen `ReferenceFileStagePayload`, validated where it is forwarded.
    Stage { params: serde_json::Value },
    #[serde(rename_all = "camelCase")]
    Remove { attachment_id: String },
}

/// One file the desktop chat lens stages on the pane's own host.
///
/// The type mirrors the reply the HTTP `POST /api/v1/reference-chat/{sessionId}/files` route
/// answers, so the GUI maps both transports through one path: a receipt, its display name and
/// the editable `@path ` mention the submitted text carries. Bytes never reach the browser as
/// a path the agent could not open — they are written into the pane's own working directory,
/// on the host that owns the pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopChatFileReply {
    pub status: u16,
    pub body: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopReferenceChatIdentity {
    pub host_id: String,
    pub owner_id: String,
    pub epoch: String,
}

/// One connected remote desktop viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdHostSession {
    pub session_id: String,
    pub client_name: String,
}

/// One remote desktop consent prompt awaiting the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdHostPending {
    pub request_id: String,
    pub client_name: String,
}

fn rd_default_true() -> bool {
    true
}

/// Active RD agent driver lease summary shown in host state and status replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentLeaseSummary {
    pub controller_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
    pub claimed_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RdHandoffStatus {
    Idle,
    Pending,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdHandoffRecord {
    pub request_id: String,
    pub status: RdHandoffStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_id: Option<String>,
    pub requested_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RdAgentScreenshotFormat {
    #[default]
    Png,
    Jpeg,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentCropRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub normalized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RdAgentMouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RdAgentInputAction {
    MouseMove {
        x: f32,
        y: f32,
        #[serde(default)]
        normalized: bool,
    },
    MouseDown {
        #[serde(default)]
        button: RdAgentMouseButton,
    },
    MouseUp {
        #[serde(default)]
        button: RdAgentMouseButton,
    },
    Click {
        x: f32,
        y: f32,
        #[serde(default)]
        button: RdAgentMouseButton,
        #[serde(default = "rd_default_click_count")]
        count: u32,
        #[serde(default)]
        normalized: bool,
    },
    Drag {
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
        #[serde(default)]
        button: RdAgentMouseButton,
        #[serde(default = "rd_default_drag_steps")]
        steps: u32,
        #[serde(default = "rd_default_drag_duration")]
        duration_ms: u64,
        #[serde(default)]
        normalized: bool,
    },
    Scroll {
        dx: f32,
        dy: f32,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        #[serde(default)]
        normalized: bool,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    KeyPress {
        key: String,
        #[serde(default = "rd_default_key_hold_ms")]
        hold_ms: u64,
    },
    Hotkey {
        keys: Vec<String>,
    },
    TypeText {
        text: String,
        #[serde(default = "rd_default_type_delay_ms")]
        delay_ms: u64,
        #[serde(default)]
        paste_mode: bool,
    },
    ReleaseAll,
}

fn rd_default_click_count() -> u32 {
    1
}
fn rd_default_drag_steps() -> u32 {
    10
}
fn rd_default_drag_duration() -> u64 {
    200
}
fn rd_default_key_hold_ms() -> u64 {
    50
}
fn rd_default_type_delay_ms() -> u64 {
    20
}

/// What a remote desktop share lets its viewer do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RdShareScope {
    Watch,
    Control,
}

/// One operation on a host's remote desktop shares (`remoteDesktopShareV1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum RdShareOp {
    #[serde(rename_all = "camelCase")]
    Issue {
        label: String,
        scope: RdShareScope,
        ttl_secs: u32,
    },
    List,
    #[serde(rename_all = "camelCase")]
    Revoke {
        grant_id: String,
    },
    /// Spends a ticket another owner issued; always over the relay.
    #[serde(rename_all = "camelCase")]
    Redeem {
        grant_id: String,
        ticket: String,
    },
}

/// FFmpeg-free JSON wire protocol for `remoteDesktopAgentV1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum RdAgentOp {
    Status,
    #[serde(rename_all = "camelCase")]
    DriverClaim {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_secs: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    DriverHeartbeat {
        lease_token: String,
    },
    #[serde(rename_all = "camelCase")]
    DriverRelease {
        lease_token: String,
    },
    ScreenInfo,
    #[serde(rename_all = "camelCase")]
    Screenshot {
        #[serde(default)]
        format: RdAgentScreenshotFormat,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_edge: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<RdAgentCropRect>,
        #[serde(default)]
        include_cursor: bool,
    },
    #[serde(rename_all = "camelCase")]
    WaitScreenChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_frame_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    SwitchDisplay {
        display_index: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Action {
        action: RdAgentInputAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Batch {
        actions: Vec<RdAgentInputAction>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ReleaseAll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    ClipboardRead,
    #[serde(rename_all = "camelCase")]
    ClipboardWrite {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RequestHelp {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_token: Option<String>,
    },
    HandoffStatus,
    #[serde(rename_all = "camelCase")]
    DoneHandoff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
    },
    Disconnect,
}

impl RdAgentOp {
    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::SwitchDisplay { .. }
                | Self::Action { .. }
                | Self::Batch { .. }
                | Self::ReleaseAll { .. }
                | Self::ClipboardWrite { .. }
                | Self::RequestHelp { .. }
                | Self::DoneHandoff { .. }
                | Self::DriverClaim { .. }
                | Self::DriverRelease { .. }
                | Self::Disconnect
        )
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::DriverClaim { .. } => "driverClaim",
            Self::DriverHeartbeat { .. } => "driverHeartbeat",
            Self::DriverRelease { .. } => "driverRelease",
            Self::ScreenInfo => "screenInfo",
            Self::Screenshot { .. } => "screenshot",
            Self::WaitScreenChange { .. } => "waitScreenChange",
            Self::SwitchDisplay { .. } => "switchDisplay",
            Self::Action { .. } => "action",
            Self::Batch { .. } => "batch",
            Self::ReleaseAll { .. } => "releaseAll",
            Self::ClipboardRead => "clipboardRead",
            Self::ClipboardWrite { .. } => "clipboardWrite",
            Self::RequestHelp { .. } => "requestHelp",
            Self::HandoffStatus => "handoffStatus",
            Self::DoneHandoff { .. } => "doneHandoff",
            Self::Disconnect => "disconnect",
        }
    }
}

/// Stable refusal error code returned when an RD input action targets an application outside
/// the configured per-app allowlist (`--app` / `allowedApps`).
pub const RD_APP_NOT_ALLOWED_CODE: &str = "RD_APP_NOT_ALLOWED";

/// Environment variable used by `ferryx-cli rd mcp --app ...` to pass the validated per-app
/// allowlist (serialized JSON string array) to the stdio MCP runtime.
pub const RD_ALLOWED_APPS_ENV: &str = "FERRYX_RD_ALLOWED_APPS";

/// Identity of the currently focused desktop application on a remote desktop host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdFocusedApp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
}

impl RdFocusedApp {
    pub fn from_name(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            ..Self::default()
        }
    }

    pub fn from_bundle_id(bundle_id: impl Into<String>) -> Self {
        Self {
            bundle_id: Some(bundle_id.into()),
            ..Self::default()
        }
    }

    pub fn new(name: Option<String>, bundle_id: Option<String>) -> Self {
        Self {
            name,
            bundle_id,
            ..Self::default()
        }
    }

    /// Returns true if at least one non-empty application identifier is present.
    pub fn has_identity(&self) -> bool {
        self.identifiers().next().is_some()
    }

    /// Iterates non-empty app identifiers (`name`, `bundle_id`, `process_name`).
    pub fn identifiers(&self) -> impl Iterator<Item = &str> {
        [
            self.name.as_deref(),
            self.bundle_id.as_deref(),
            self.process_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    }

    /// Human-readable summary of the focused app for refusal messages.
    pub fn display_label(&self) -> String {
        match (
            self.name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            self.bundle_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(name), Some(bundle)) => format!("{name} ({bundle})"),
            (Some(name), None) => name.to_owned(),
            (None, Some(bundle)) => bundle.to_owned(),
            (None, None) => self
                .process_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned(),
        }
    }
}

/// Optional per-app scoping policy attached to RD agent sessions / tool calls.
///
/// Backwards-compatible: `allowedApps` defaults to empty (unrestricted) and is omitted on the
/// wire when empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentAppPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_apps: Vec<String>,
}

/// Structured refusal returned when a focused application is outside the active [`AppAllowlist`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAppAllowlistRefusal {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_app: Option<RdFocusedApp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_apps: Vec<String>,
}

/// Normalized, wildcard-free per-app allowlist for Remote Desktop input gating.
///
/// - Normalizes application names and bundle IDs case-insensitively.
/// - Refuses empty entries, control characters, and any wildcard (`*` or `?`).
/// - Fails closed when non-empty and the focused application is unknown or not listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppAllowlist {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allowed_apps: Vec<String>,
}

impl AppAllowlist {
    /// Parses, validates, normalizes (ASCII lowercase), and deduplicates allowlist entries.
    pub fn parse<I, S>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = Vec::new();
        for raw in entries {
            let token = normalize_app_allowlist_entry(raw.as_ref())?;
            if !normalized.iter().any(|existing| existing == &token) {
                normalized.push(token);
            }
        }
        Ok(Self {
            allowed_apps: normalized,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.allowed_apps.is_empty()
    }

    pub fn entries(&self) -> &[String] {
        &self.allowed_apps
    }

    pub fn into_entries(self) -> Vec<String> {
        self.allowed_apps
    }

    pub fn as_policy(&self) -> RdAgentAppPolicy {
        RdAgentAppPolicy {
            allowed_apps: self.allowed_apps.clone(),
        }
    }

    /// Returns `true` if `candidate` (app name, bundle ID, or executable name) matches an entry.
    pub fn matches_identifier(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        self.allowed_apps
            .iter()
            .any(|allowed| app_identifier_matches(allowed, &lower))
    }

    /// Returns `true` if any identifier on `focused` matches an entry in this allowlist.
    pub fn matches_focused_app(&self, focused: &RdFocusedApp) -> bool {
        focused
            .identifiers()
            .any(|ident| self.matches_identifier(ident))
    }

    /// Checks whether input actions may target `focused` under this allowlist.
    ///
    /// Empty allowlist permits all apps. Non-empty allowlist fails closed if `focused` is `None`,
    /// lacks identity, or does not match any allowlisted app name or bundle ID.
    pub fn check_focused_app(
        &self,
        focused: Option<&RdFocusedApp>,
    ) -> Result<(), RdAppAllowlistRefusal> {
        if self.is_empty() {
            return Ok(());
        }
        let Some(app) = focused.filter(|app| app.has_identity()) else {
            return Err(RdAppAllowlistRefusal {
                code: RD_APP_NOT_ALLOWED_CODE.to_owned(),
                message: format!(
                    "Remote desktop input refused: active focused application is unknown and cannot be verified against allowed apps [{}]",
                    self.allowed_apps.join(", ")
                ),
                focused_app: None,
                allowed_apps: self.allowed_apps.clone(),
            });
        };
        if self.matches_focused_app(app) {
            return Ok(());
        }
        Err(RdAppAllowlistRefusal {
            code: RD_APP_NOT_ALLOWED_CODE.to_owned(),
            message: format!(
                "Remote desktop input refused: focused application `{}` is not in allowed apps [{}]",
                app.display_label(),
                self.allowed_apps.join(", ")
            ),
            focused_app: Some(app.clone()),
            allowed_apps: self.allowed_apps.clone(),
        })
    }

    /// Returns `true` if `op` must be checked against an active per-app allowlist.
    ///
    /// Covers input actions (excluding emergency `ReleaseAll`), batches, clipboard read/write,
    /// and display switching while keeping observation, driver lease, and handoff ops permitted.
    pub fn op_requires_allowlist(op: &RdAgentOp) -> bool {
        match op {
            RdAgentOp::Action {
                action: RdAgentInputAction::ReleaseAll,
                ..
            }
            | RdAgentOp::ReleaseAll { .. } => false,
            RdAgentOp::Action { .. }
            | RdAgentOp::Batch { .. }
            | RdAgentOp::ClipboardWrite { .. }
            | RdAgentOp::ClipboardRead
            | RdAgentOp::SwitchDisplay { .. } => true,
            _ => false,
        }
    }

    /// Checks whether `op` is permitted for `focused`.
    ///
    /// Enforces the allowlist on input, clipboard (`ClipboardRead`, `ClipboardWrite`), and
    /// `SwitchDisplay` operations while preserving emergency `ReleaseAll` and observation /
    /// lease / handoff operations (`Status`, `ScreenInfo`, `Screenshot`, `WaitScreenChange`,
    /// `DriverClaim`, `DriverRelease`, `HandoffStatus`, `RequestHelp`).
    pub fn check_op(
        &self,
        op: &RdAgentOp,
        focused: Option<&RdFocusedApp>,
    ) -> Result<(), RdAppAllowlistRefusal> {
        if self.is_empty() || !Self::op_requires_allowlist(op) {
            return Ok(());
        }
        self.check_focused_app(focused)
    }
}

fn normalize_app_allowlist_entry(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("RD --app allowlist entry must not be empty".to_owned());
    }
    if trimmed.len() > 256 {
        return Err("RD --app allowlist entry must be at most 256 bytes".to_owned());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("RD --app allowlist entry must not contain control characters".to_owned());
    }
    if trimmed.contains('*') || trimmed.contains('?') {
        return Err(format!(
            "RD --app allowlist entry `{trimmed}` must not contain wildcards (`*` or `?`)"
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn strip_app_extension(token: &str) -> &str {
    for suffix in [".app", ".exe"] {
        if let Some(stem) = token.strip_suffix(suffix) {
            if !stem.is_empty() {
                return stem;
            }
        }
    }
    token
}

fn app_identifier_matches(allowed_lower: &str, candidate_lower: &str) -> bool {
    if allowed_lower == candidate_lower {
        return true;
    }
    strip_app_extension(allowed_lower) == strip_app_extension(candidate_lower)
}

/// The remote desktop host as the Settings section shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdHostState {
    pub enabled: bool,
    pub running: bool,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub sessions: Vec<RdHostSession>,
    pub pending: Vec<RdHostPending>,
    pub error: Option<String>,
    /// Whether guests may talk into this host's virtual microphone. On by default; a daemon
    /// without `remoteDesktopMicV1` omits it.
    #[serde(default)]
    pub allow_microphone: bool,
    /// The host's virtual microphone; absent from a daemon without `remoteDesktopMicV1`.
    #[serde(default)]
    pub mic: Option<RdHostMicState>,
    /// Whether coding agents may view and drive this host through `remoteDesktopAgentV1`.
    #[serde(default = "rd_default_true")]
    pub allow_agent_control: bool,
    /// Active RD agent driver lease, if an agent currently holds input control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_lease: Option<RdAgentLeaseSummary>,
    /// Current or latest RD human handoff request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_handoff: Option<RdHandoffRecord>,
}

/// Readiness of the host's virtual microphone (the wire `MicSinkState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RdHostMicSink {
    Ready,
    NotInstalled,
    Unsupported,
    Failed,
    NeedsUpdate,
}

/// The host's virtual microphone as host settings show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdHostMicState {
    pub sink: RdHostMicSink,
    /// Device names of the guests talking into it now.
    #[serde(default)]
    pub active_guests: Vec<String>,
    /// Contract version of the installed driver, where the microphone is a driver.
    #[serde(default)]
    pub installed_version: Option<u32>,
    /// Contract version this build needs, where the microphone is a driver.
    #[serde(default)]
    pub bundled_version: Option<u32>,
    /// Whether host settings can install, update or remove the driver from this build. Filled
    /// by the GUI, which owns the bundle and the administrator prompt.
    #[serde(default)]
    pub installable: bool,
    /// Why the driver cannot be managed here, when it cannot.
    #[serde(default)]
    pub notice: Option<String>,
    /// The background service predates microphones and must be updated first.
    #[serde(default)]
    pub daemon_outdated: bool,
}

/// What a prompt asks for: pick one of its options, approve or reject an action, or type text.
/// An approval answer changes what the agent may do, so a client confirms it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentPromptViewKind {
    Choice,
    Approval,
    FreeText,
}

/// One option of a prompt. `key` is the option's index on the card, as the answer names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPromptViewOption {
    pub key: String,
    pub label: String,
}

/// The answer to an `AgentPromptView`: exactly one of an option's `key` or free `text`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPromptAnswerInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// The prompt an agent pane is asking, and the screen revision it was read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPromptView {
    pub prompt_id: String,
    pub screen_revision: String,
    pub question: String,
    pub options: Vec<AgentPromptViewOption>,
    pub kind: AgentPromptViewKind,
    /// Picking an option must be confirmed first (approval, plan and menu prompts), by the same
    /// rule the remote chat applies.
    pub needs_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_status: Option<String>,
}

/// Authenticated identity of a paired DAG subscription. The desktop names the host
/// and the host's own workspace id; the remote resolves the root itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDagBinding {
    pub host_id: String,
    pub generation: ferryx_foundation::scoped_contracts::Epoch,
    pub remote_workspace_id: String,
}

/// Desktop-directed remote event names emitted on `SubscribeRemoteEvents` without bumping
/// `DAEMON_PROTOCOL_VERSION`.
pub const DAEMON_EVENT_TERMINAL_BELL: &str = "terminal_bell";
pub const DAEMON_EVENT_DESKTOP_NOTIFICATION: &str = "desktop_notification";
/// A long shell command ended, as reported by the shell's OSC 133 marks.
pub const DAEMON_EVENT_COMMAND_FINISHED: &str = "command_finished";
pub const DAEMON_EVENT_AGENT_ATTENTION_DELTA: &str = "agent_attention_delta";
pub const DAEMON_EVENT_AGENT_ATTENTION_REMOVED: &str = "agent_attention_removed";
/// A pane's process ended without anyone closing the pane.
pub const DAEMON_EVENT_SESSION_EXITED: &str = "session_exited";

/// One desktop-directed remote event, streamed after `SubscribeRemoteEventsOk`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRemoteEvent {
    pub event: String,
    pub payload: serde_json::Value,
}

/// One state report from the Ferryx agent extension running inside a PTY session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStateReport {
    pub session_id: String,
    pub state: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_session")]
    pub provider_session: Option<AgentProviderSession>,
    /// Present when the agent can name what it is blocked on, so the inbox can show the question.
    #[serde(default)]
    pub detail: Option<String>,
    /// Files the agent is touching, at most [`AGENT_STATE_REPORT_MAX_FILES`] entries of at most
    /// [`AGENT_STATE_REPORT_MAX_FILE_CHARS`] characters each. Absent from older reporters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    /// The agent's last action in one line, at most [`AGENT_STATE_REPORT_MAX_TEXT_CHARS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    /// Why the agent guard runs in a degraded policy for this session, when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_policy_reason: Option<String>,
    /// The model the agent said it started on (claude and codex SessionStart), so a supervisor
    /// lane can read back a pinned model. Absent from older reporters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Most `files` one [`AgentStateReport`] keeps.
pub const AGENT_STATE_REPORT_MAX_FILES: usize = 32;

/// Longest file entry, in characters, one [`AgentStateReport`] keeps.
pub const AGENT_STATE_REPORT_MAX_FILE_CHARS: usize = 512;

/// Longest `last_action` / `degraded_policy_reason`, in characters; the hook's detail cap.
pub const AGENT_STATE_REPORT_MAX_TEXT_CHARS: usize = 500;

fn truncate_chars(text: &mut String, max: usize) {
    if let Some((index, _)) = text.char_indices().nth(max) {
        text.truncate(index);
    }
}

impl AgentStateReport {
    /// Clamps the optional team-machine fields to their wire bounds. A report from an untrusted
    /// reporter goes through this before it is stored or forwarded.
    pub fn clamp_optional_fields(&mut self) {
        if let Some(files) = self.files.as_mut() {
            files.truncate(AGENT_STATE_REPORT_MAX_FILES);
            for file in files.iter_mut() {
                truncate_chars(file, AGENT_STATE_REPORT_MAX_FILE_CHARS);
            }
        }
        for text in [
            self.last_action.as_mut(),
            self.degraded_policy_reason.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            truncate_chars(text, AGENT_STATE_REPORT_MAX_TEXT_CHARS);
        }
    }
}

/// One line on the agent-state socket: an [`AgentStateReport`] plus the hook's guard decision and
/// whether the report is about a failed turn.
///
/// These travel on the line rather than on the report because the report is also the
/// `MachineSessionMetadata` payload, whose fields are pinned by the wire schema fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStateReportLine {
    #[serde(flatten)]
    pub report: AgentStateReport,
    /// The guard decision on the action this report describes, in [`AgentGuardEvent`] shape. A
    /// shape this build cannot read is dropped rather than failing the whole report.
    #[serde(default, deserialize_with = "deserialize_lenient_option")]
    pub guard_event: Option<AgentGuardEvent>,
    /// The agent says its turn just ended in an error. Absent from older hooks.
    #[serde(default)]
    pub turn_failed: bool,
    /// The agent says a new turn just started (e.g. `UserPromptSubmit`). Absent from older hooks.
    #[serde(default)]
    pub turn_started: bool,
    /// Every permission request the agent holds open now. Absent from reporters that do not say.
    #[serde(default, deserialize_with = "deserialize_lenient_option")]
    pub permissions: Option<Vec<ferryx_remote_chat::types::PendingPermission>>,
}

/// What an agent guard rule does with a matching action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentGuardAction {
    Allow,
    /// Runs, and is reported.
    Warn,
    Ask,
    Deny,
}

/// One agent guard rule: actions whose text matches `pattern` get `action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardRule {
    pub id: String,
    pub pattern: String,
    pub action: AgentGuardAction,
    /// Limits the rule to one provider; absent applies it to every provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardRulesGetReq {
    pub request_id: String,
    /// The rules in effect for one session; absent reads the host-wide rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardRulesSetReq {
    pub request_id: String,
    pub rules: Vec<AgentGuardRule>,
    /// Compare-and-set: the write is refused when the stored revision differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardRulesResp {
    pub request_id: String,
    pub revision: u64,
    pub rules: Vec<AgentGuardRule>,
}

/// What the guard does with a command it would hold or refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentGuardMode {
    Off,
    /// Decisions are reported, never enforced.
    Warn,
    Enforce,
}

/// The guard settings every pane on this host runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardSettings {
    pub mode: AgentGuardMode,
    /// The verdict for a shell command the guard cannot read.
    pub opaque_shell: AgentGuardAction,
}

/// One guard decision on one agent action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGuardEvent {
    pub event_id: String,
    pub session_id: String,
    pub action: AgentGuardAction,
    /// The rule that decided; absent when the default policy did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    /// The guarded action as the agent stated it, bounded like `AgentStateReport::last_action`.
    pub summary: String,
    pub decided_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_policy_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitOwnerResolveReq {
    pub request_id: String,
    pub repo_id: String,
    pub commit_sha: String,
}

/// How sure an attribution is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommitOwnerConfidence {
    /// The commit itself names this session (its trailer or note).
    Recorded,
    /// Inferred from the session's working tree and timing.
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitOwner {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    pub confidence: CommitOwnerConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitOwnerResolveResp {
    pub request_id: String,
    pub commit_sha: String,
    /// Absent when no session can be named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<CommitOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchCrossProviderReq {
    pub request_id: String,
    pub query: String,
    /// Providers to search; empty searches every indexed provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    pub limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchHit {
    pub provider: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub snippet: String,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchCrossProviderResp {
    pub request_id: String,
    pub hits: Vec<HistorySearchHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Some provider could not be searched; `hits` covers the rest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadWindowAcquireReq {
    pub request_id: String,
    /// What the window is for (`build`, `test`, `agent`), as the caller names it.
    pub workload: String,
    pub weight: u32,
    pub ttl_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadWindowReleaseReq {
    pub request_id: String,
    pub window_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadWindowResp {
    pub request_id: String,
    pub granted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One provider account profile. It names the account and never carries a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfile {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfilesListReq {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfilesListResp {
    pub request_id: String,
    pub profiles: Vec<AccountProfile>,
    /// Profile ids in fallback order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfilesUpsertReq {
    pub request_id: String,
    pub profile: AccountProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfilesDeleteReq {
    pub request_id: String,
    pub profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfilesSetChainReq {
    pub request_id: String,
    pub provider: String,
    /// Profile ids in fallback order.
    pub chain: Vec<String>,
}

/// The input fence of one PTY as the host holds it: the last sequenced input it accepted and the
/// last one the PTY writer committed, for the current incarnation and epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInputAckSnapshotResp {
    pub session_id: String,
    pub pty_incarnation: String,
    pub input_epoch: u64,
    pub accepted_seq: u64,
    pub committed_seq: u64,
}

/// Which runtime owns a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LiveSessionKind {
    Local,
    Ssh,
    Paired,
}

/// One session's live identity, as opposed to its registered ID.
///
/// local_child_* is set only for Local; remote_pid only for Ssh/Paired and is host-scoped
/// (it names a process on the remote host, never a local pid).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionInfo {
    pub kind: LiveSessionKind,
    pub backend_id: String,
    pub local_child_pid: Option<u32>,
    pub local_child_start_time: Option<u64>,
    pub remote_pid: Option<u32>,
    pub reader_open: bool,
    pub connected: bool,
}

impl LiveSessionInfo {
    /// A local PTY. It has no transport, so it is connected exactly while its reader runs.
    pub fn local(
        backend_id: String,
        child_pid: Option<u32>,
        child_start_time: Option<u64>,
        reader_open: bool,
    ) -> Self {
        Self {
            kind: LiveSessionKind::Local,
            backend_id,
            local_child_pid: child_pid,
            local_child_start_time: child_start_time,
            remote_pid: None,
            reader_open,
            connected: reader_open,
        }
    }

    /// An SSH or paired session. Takes the typed RemotePid so a remote pid can never be
    /// passed where a local pid is expected; a Local kind is coerced to Ssh.
    pub fn remote(
        kind: LiveSessionKind,
        backend_id: String,
        remote_pid: Option<crate::RemotePid>,
        reader_open: bool,
        connected: bool,
    ) -> Self {
        let kind = match kind {
            LiveSessionKind::Local => LiveSessionKind::Ssh,
            other => other,
        };
        Self {
            kind,
            backend_id,
            local_child_pid: None,
            local_child_start_time: None,
            remote_pid: remote_pid.map(|pid| pid.0),
            reader_open,
            connected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_pid_is_never_placed_in_local_child_pid() {
        for kind in [
            LiveSessionKind::Ssh,
            LiveSessionKind::Paired,
            LiveSessionKind::Local,
        ] {
            let info =
                LiveSessionInfo::remote(kind, "r".into(), Some(crate::RemotePid(1234)), true, true);
            assert_eq!(info.local_child_pid, None);
            assert_eq!(info.local_child_start_time, None);
            assert_eq!(info.remote_pid, Some(1234));
            assert_ne!(info.kind, LiveSessionKind::Local);
        }
        let local = LiveSessionInfo::local("l".into(), Some(55), None, true);
        assert_eq!(local.remote_pid, None);
        assert_eq!(local.local_child_pid, Some(55));
    }

    #[test]
    fn segmented_history_is_rebuilt_only_when_the_flat_history_was_left_out() {
        let segment = |cols, bytes: &'static [u8]| HistorySegmentWire {
            cols: Some(cols),
            rows: Some(24),
            bytes: Bytes::from_static(bytes),
        };
        let mut history = Bytes::new();
        let mut segments = vec![segment(80, b"before "), segment(120, b"after")];
        restore_segmented_history(&mut history, &mut segments);
        assert_eq!(history.as_ref(), b"before after");
        assert_eq!(
            segments,
            vec![segment(80, b"before "), segment(120, b"after")]
        );
        // Each segment is now a view of the rebuilt history, not a second copy.
        assert_eq!(segments[1].bytes.as_ptr(), history[7..].as_ptr());

        // A legacy answer carries both; its flat history is kept as sent.
        let mut history = Bytes::from_static(b"flat");
        let mut segments = vec![segment(80, b"flat")];
        restore_segmented_history(&mut history, &mut segments);
        assert_eq!(history.as_ref(), b"flat");
    }

    #[test]
    fn agent_state_report_treats_malformed_provider_session_as_absent() {
        // Given: an otherwise valid extension report with an invalid provider key.
        let report = r#"{"sessionId":"pty-1","state":"working","agent":"omo","providerSession":{"key":"invented","id":"provider-1"}}"#;

        // When: the report crosses the daemon protocol boundary.
        let decoded: AgentStateReport = serde_json::from_str(report).expect("decode report");

        // Then: state delivery survives, but the malformed provider reference does not.
        assert_eq!(decoded.provider_session, None);
    }

    #[test]
    fn rd_app_allowlist_normalizes_rejects_wildcards_and_enforces_focused_app() {
        // Rejects empty, whitespace, control characters, and wildcards.
        for bad in ["", "   ", "*", "com.apple.*", "*Safari*", "App?", "bad\napp"] {
            assert!(
                AppAllowlist::parse([bad]).is_err(),
                "`{bad}` must be rejected"
            );
        }

        // Case-insensitive normalization and deduplication preserving order.
        let allowlist = AppAllowlist::parse([
            "  Safari ",
            "com.apple.Safari",
            "safari",
            "Visual Studio Code.app",
            "notepad.exe",
        ])
        .unwrap();
        assert_eq!(
            allowlist.entries(),
            &[
                "safari".to_owned(),
                "com.apple.safari".to_owned(),
                "visual studio code.app".to_owned(),
                "notepad.exe".to_owned(),
            ]
        );

        // Matches by name, bundle ID, or process name (including optional .app/.exe suffix).
        assert!(allowlist
            .check_focused_app(Some(&RdFocusedApp::from_name("SAFARI")))
            .is_ok());
        assert!(allowlist
            .check_focused_app(Some(&RdFocusedApp::from_bundle_id("COM.APPLE.SAFARI")))
            .is_ok());
        assert!(allowlist
            .check_focused_app(Some(&RdFocusedApp::from_name("Visual Studio Code")))
            .is_ok());
        assert!(allowlist
            .check_focused_app(Some(&RdFocusedApp {
                process_name: Some("Notepad".to_owned()),
                ..RdFocusedApp::default()
            }))
            .is_ok());

        // Fails closed when focused app is missing or outside allowlist.
        let missing = allowlist.check_focused_app(None).unwrap_err();
        assert_eq!(missing.code, RD_APP_NOT_ALLOWED_CODE);
        assert!(missing.focused_app.is_none());

        let denied = allowlist
            .check_focused_app(Some(&RdFocusedApp::new(
                Some("Terminal".to_owned()),
                Some("com.apple.Terminal".to_owned()),
            )))
            .unwrap_err();
        assert_eq!(denied.code, RD_APP_NOT_ALLOWED_CODE);
        assert_eq!(
            denied.focused_app.as_ref().and_then(|a| a.name.as_deref()),
            Some("Terminal")
        );

        // Op gating: blocks input, clipboard read/write, and switchDisplay; allows Status,
        // ScreenInfo, Screenshot, WaitScreenChange, DriverClaim/Release, HandoffStatus,
        // RequestHelp, and emergency ReleaseAll.
        let click = RdAgentOp::Action {
            action: RdAgentInputAction::Click {
                x: 10.0,
                y: 20.0,
                button: RdAgentMouseButton::Left,
                count: 1,
                normalized: false,
            },
            lease_token: None,
        };
        let other_app = RdFocusedApp::from_name("Finder");
        let allowed_app = RdFocusedApp::from_name("Safari");
        for gated in [
            click,
            RdAgentOp::ClipboardRead,
            RdAgentOp::ClipboardWrite {
                text: "hello".into(),
                lease_token: None,
            },
            RdAgentOp::SwitchDisplay {
                display_index: 1,
                lease_token: None,
            },
        ] {
            assert_eq!(
                allowlist.check_op(&gated, Some(&other_app)).unwrap_err().code,
                RD_APP_NOT_ALLOWED_CODE,
                "gated op {:?} must deny non-allowlisted app",
                gated.name()
            );
            assert_eq!(
                allowlist.check_op(&gated, None).unwrap_err().code,
                RD_APP_NOT_ALLOWED_CODE,
                "gated op {:?} must fail closed when focused app is unknown",
                gated.name()
            );
            assert!(
                allowlist.check_op(&gated, Some(&allowed_app)).is_ok(),
                "gated op {:?} must allow allowlisted app",
                gated.name()
            );
        }
        for exempted in [
            RdAgentOp::Status,
            RdAgentOp::ScreenInfo,
            RdAgentOp::Screenshot {
                format: RdAgentScreenshotFormat::Jpeg,
                quality: None,
                max_edge: None,
                crop: None,
                include_cursor: true,
            },
            RdAgentOp::WaitScreenChange {
                last_frame_id: None,
                timeout_ms: None,
            },
            RdAgentOp::DriverClaim { ttl_secs: None },
            RdAgentOp::DriverRelease {
                lease_token: "tok".into(),
            },
            RdAgentOp::HandoffStatus,
            RdAgentOp::RequestHelp {
                reason: "2FA".into(),
                lease_token: None,
            },
            RdAgentOp::ReleaseAll { lease_token: None },
            RdAgentOp::Action {
                action: RdAgentInputAction::ReleaseAll,
                lease_token: None,
            },
        ] {
            assert!(
                allowlist.check_op(&exempted, Some(&other_app)).is_ok(),
                "exempt op {:?} must remain allowed",
                exempted.name()
            );
            assert!(
                allowlist.check_op(&exempted, None).is_ok(),
                "exempt op {:?} must remain allowed when focus unknown",
                exempted.name()
            );
        }

        // Backwards-compatible serde defaults: empty object deserializes with empty allowedApps
        // and omits allowedApps when empty.
        let empty_policy: RdAgentAppPolicy = serde_json::from_str("{}").unwrap();
        assert!(empty_policy.allowed_apps.is_empty());
        assert_eq!(serde_json::to_string(&empty_policy).unwrap(), "{}");

        let populated_json = serde_json::to_string(&allowlist.as_policy()).unwrap();
        assert!(populated_json.contains("allowedApps"));
        let round_trip: RdAgentAppPolicy = serde_json::from_str(&populated_json).unwrap();
        assert_eq!(round_trip.allowed_apps, allowlist.entries());
    }
}
